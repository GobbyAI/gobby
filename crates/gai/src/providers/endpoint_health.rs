//! Dormant coordination and snapshots for configured endpoint health.

use std::collections::HashMap;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout};

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const PENDING: &str = "probe pending";
const FAILED: &str = "Endpoint health probe failed";
const MISSING: &str = "probe returned no result";

/// An endpoint's public configuration projection. The caller supplies a
/// revision that changes when its probe binding changes.
#[derive(Clone, PartialEq, Eq)]
pub struct HealthTarget {
    pub name: String,
    pub protocol: String,
    pub provider_label: String,
    pub wire_api: String,
    pub api_base: Option<String>,
    pub model: String,
    pub revision: u64,
}

/// A successful probe's public facts.
pub struct ProbeSuccess {
    pub served_model: String,
    pub model_count: usize,
}

/// A defensive copy of one endpoint's current public status.
#[derive(Clone, Serialize)]
pub struct HealthRow {
    name: String,
    protocol: String,
    provider_label: String,
    wire_api: String,
    api_base: Option<String>,
    model: String,
    healthy: bool,
    served_model: Option<String>,
    model_count: Option<usize>,
    error: Option<&'static str>,
}

impl HealthRow {
    fn failed(target: &HealthTarget, error: &'static str) -> Self {
        Self {
            name: target.name.clone(),
            protocol: target.protocol.clone(),
            provider_label: target.provider_label.clone(),
            wire_api: target.wire_api.clone(),
            api_base: target.api_base.clone(),
            model: target.model.clone(),
            healthy: false,
            served_model: None,
            model_count: None,
            error: Some(error),
        }
    }
}

/// The owned loop and cached snapshot. Dropping the owner cancels its probes.
pub struct EndpointHealth {
    rows: watch::Receiver<Vec<HealthRow>>,
    task: JoinHandle<()>,
}

impl EndpointHealth {
    /// Seed pending rows and start the explicitly enabled loop. Failed
    /// configuration projection (`None`) keeps the previous configuration.
    /// Call from a Tokio runtime.
    pub fn start<F>(mut config: watch::Receiver<Option<Vec<HealthTarget>>>, probe: F) -> Self
    where
        F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeSuccess>> + Send + Sync + 'static,
    {
        let targets = config.borrow_and_update().clone().unwrap_or_default();
        let pending = targets
            .iter()
            .map(|target| HealthRow::failed(target, PENDING))
            .collect();
        let (snapshot, rows) = watch::channel(pending);
        let task = tokio::spawn(run(config, targets, snapshot, probe));
        Self { rows, task }
    }

    /// Read the current snapshot without configuration or probe I/O.
    pub fn snapshot(&self) -> Vec<HealthRow> {
        self.rows.borrow().clone()
    }
}

impl Drop for EndpointHealth {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run<F>(
    mut config: watch::Receiver<Option<Vec<HealthTarget>>>,
    mut targets: Vec<HealthTarget>,
    snapshot: watch::Sender<Vec<HealthRow>>,
    probe: F,
) where
    F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeSuccess>> + Send + Sync,
{
    let mut due = Instant::now();
    loop {
        tokio::select! {
            biased;
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                if update_targets(config.borrow_and_update().as_deref(), &mut targets, &snapshot) {
                    due = Instant::now();
                }
                continue;
            }
            () = sleep_until(due) => {}
        }

        let mut batch = std::pin::pin!(probe_batch(targets.clone(), &probe));
        let mut stale = false;
        loop {
            tokio::select! {
                biased;
                changed = config.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    stale |= update_targets(
                        config.borrow_and_update().as_deref(), &mut targets, &snapshot
                    );
                }
                rows = &mut batch => {
                    // Keep the configuration read guard through publication so
                    // a concurrent writer cannot slip in after the final check.
                    let latest = config.borrow_and_update();
                    stale |= update_targets(latest.as_deref(), &mut targets, &snapshot);
                    if !stale {
                        snapshot.send_replace(rows);
                    }
                    break;
                }
            }
        }
        due = Instant::now();
        if !stale {
            due += REFRESH_INTERVAL;
        }
    }
}

fn update_targets(
    incoming: Option<&[HealthTarget]>,
    current: &mut Vec<HealthTarget>,
    snapshot: &watch::Sender<Vec<HealthRow>>,
) -> bool {
    let Some(incoming) = incoming.filter(|incoming| *incoming != current.as_slice()) else {
        return false;
    };
    let rows = {
        let previous = snapshot.borrow();
        let existing: HashMap<_, _> = current
            .iter()
            .zip(previous.iter())
            .map(|(target, row)| (&target.name, (target, row)))
            .collect();
        incoming
            .iter()
            .map(|target| {
                existing
                    .get(&target.name)
                    .filter(|(old, _)| *old == target)
                    .map_or_else(
                        || HealthRow::failed(target, PENDING),
                        |(_, row)| (*row).clone(),
                    )
            })
            .collect()
    };
    incoming.clone_into(current);
    snapshot.send_replace(rows);
    true
}

async fn probe_batch<F>(targets: Vec<HealthTarget>, probe: &F) -> Vec<HealthRow>
where
    F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeSuccess>>,
{
    let mut rows = Vec::with_capacity(targets.len());
    let mut jobs = JoinSet::new();
    for (index, target) in targets.into_iter().enumerate() {
        rows.push(HealthRow::failed(&target, FAILED));
        let future = probe(target);
        jobs.spawn(async move { (index, timeout(PROBE_TIMEOUT, future).await) });
    }
    while let Some(result) = jobs.join_next().await {
        if let Ok((index, Ok(outcome))) = result {
            let row = &mut rows[index];
            if let Some(outcome) = outcome {
                row.healthy = true;
                row.served_model = Some(outcome.served_model);
                row.model_count = Some(outcome.model_count);
                row.error = None;
            } else {
                row.error = Some(MISSING);
            }
        }
    }
    rows
}
