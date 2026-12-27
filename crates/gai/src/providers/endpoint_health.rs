//! Dormant coordination and snapshots for configured endpoint health.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde::Serialize;
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout};
use url::Url;

use crate::config::AiConfigSnapshot;

/// The published configuration a bound owner's probes take their authority from.
pub(crate) type Authority = watch::Receiver<Option<Arc<AiConfigSnapshot>>>;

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

/// A probe's result: the endpoint answered with a usable catalog, or it answered and the
/// configured model selection refused it.
pub enum ProbeOutcome {
    Healthy(ProbeSuccess),
    Refused(ProbeRefusal),
}

/// Why a vLLM endpoint's catalog refused the configured model. The published reason is
/// fixed text with no base, model or catalog content.
pub enum ProbeRefusal {
    /// `auto` selection found zero or several served models.
    VllmAutoSelection,
    /// The configured model is not in the served catalog.
    VllmModelNotServed,
}

impl ProbeRefusal {
    fn reason(&self) -> &'static str {
        match self {
            Self::VllmAutoSelection => "vLLM auto selection requires exactly one served model",
            Self::VllmModelNotServed => "vLLM endpoint does not serve the configured model",
        }
    }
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
            api_base: target.api_base.as_deref().and_then(public_api_base),
            model: target.model.clone(),
            healthy: false,
            served_model: None,
            model_count: None,
            error: Some(error),
        }
    }
}

/// The HTTP(S) origin exposed on a public health row, or `None` for any other input.
fn public_api_base(api_base: &str) -> Option<String> {
    let url = Url::parse(api_base).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host()?;
    // The origin carries scheme, host and any non-default port, never the configured path,
    // userinfo, query or fragment.
    Some(url.origin().ascii_serialization())
}

/// The owned loop and cached snapshot. [`EndpointHealth::stop`] joins the loop and its
/// probes; dropping the owner only requests their cancellation.
pub struct EndpointHealth {
    rows: watch::Receiver<Vec<HealthRow>>,
    task: JoinHandle<()>,
    stop: Option<oneshot::Sender<()>>,
}

impl EndpointHealth {
    /// Seed pending rows and start the explicitly enabled loop. Failed
    /// configuration projection (`None`) keeps the previous configuration.
    /// Call from a Tokio runtime.
    pub fn start<F>(config: watch::Receiver<Option<Vec<HealthTarget>>>, probe: F) -> Self
    where
        F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>> + Send + Sync + 'static,
    {
        Self::launch(config, None, probe)
    }

    /// [`EndpointHealth::start`] for probes whose authority is the snapshot `authority`
    /// publishes: a batch during which it publishes anything, a clear or identical
    /// values included, keeps the cached rows and probes again, and a batch that ends while
    /// it holds no snapshot keeps them until the next refresh.
    pub(crate) fn start_bound<F>(
        config: watch::Receiver<Option<Vec<HealthTarget>>>,
        authority: Authority,
        probe: F,
    ) -> Self
    where
        F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>> + Send + Sync + 'static,
    {
        Self::launch(config, Some(authority), probe)
    }

    fn launch<F>(
        mut config: watch::Receiver<Option<Vec<HealthTarget>>>,
        authority: Option<Authority>,
        probe: F,
    ) -> Self
    where
        F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>> + Send + Sync + 'static,
    {
        let targets = config.borrow_and_update().clone().unwrap_or_default();
        let pending = targets
            .iter()
            .map(|target| HealthRow::failed(target, PENDING))
            .collect();
        let (snapshot, rows) = watch::channel(pending);
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(run(config, authority, targets, snapshot, probe, stopped));
        Self {
            rows,
            task,
            stop: Some(stop),
        }
    }

    /// Read the current snapshot without configuration or probe I/O.
    pub fn snapshot(&self) -> Vec<HealthRow> {
        self.rows.borrow().clone()
    }

    /// The cached rows, as a receiver that outlives this handle.
    pub(crate) fn rows(&self) -> watch::Receiver<Vec<HealthRow>> {
        self.rows.clone()
    }

    /// Stop the loop and, on normal shutdown, return once it and every in-flight probe future
    /// are gone. A probe factory that panics synchronously after earlier spawns unwinds the
    /// loop without an awaited join of those probes.
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            // A send fails only when the loop has already ended.
            let _ = stop.send(());
        }
        // The loop returns after joining its probes; a panic or abort also ends it.
        let _ = (&mut self.task).await;
    }
}

impl Drop for EndpointHealth {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run<F>(
    mut config: watch::Receiver<Option<Vec<HealthTarget>>>,
    mut authority: Option<Authority>,
    mut targets: Vec<HealthTarget>,
    snapshot: watch::Sender<Vec<HealthRow>>,
    probe: F,
    mut stopped: oneshot::Receiver<()>,
) where
    F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>> + Send + Sync,
{
    let mut due = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => return,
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

        // Mark the authority's snapshot seen before any probe of this batch starts.
        if let Some(authority) = authority.as_mut() {
            authority.borrow_and_update();
        }
        let mut jobs = JoinSet::new();
        let mut stale = false;
        let ended = {
            let mut batch = std::pin::pin!(probe_batch(targets.clone(), &probe, &mut jobs));
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break true,
                    changed = config.changed() => {
                        if changed.is_err() {
                            break true;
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
                        // The authority's guard is held through publication as well, so its
                        // publisher cannot slip in after this check.
                        let current = authority.as_ref().map(watch::Receiver::borrow);
                        stale |= current.as_ref().is_some_and(watch::Ref::has_changed);
                        // Probes under a cleared authority have none, so their rows replace nothing.
                        let cleared = current.as_ref().is_some_and(|current| current.is_none());
                        if !stale && !cleared {
                            snapshot.send_replace(rows);
                        }
                        break false;
                    }
                }
            }
        };
        if ended {
            // Abort the in-flight probes and wait until each probe future is dropped.
            jobs.shutdown().await;
            return;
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

async fn probe_batch<F>(
    targets: Vec<HealthTarget>,
    probe: &F,
    jobs: &mut JoinSet<(
        usize,
        Result<Option<ProbeOutcome>, tokio::time::error::Elapsed>,
    )>,
) -> Vec<HealthRow>
where
    F: Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>>,
{
    let mut rows = Vec::with_capacity(targets.len());
    for (index, target) in targets.into_iter().enumerate() {
        rows.push(HealthRow::failed(&target, FAILED));
        let future = probe(target);
        jobs.spawn(async move { (index, timeout(PROBE_TIMEOUT, future).await) });
    }
    while let Some(result) = jobs.join_next().await {
        if let Ok((index, Ok(outcome))) = result {
            let row = &mut rows[index];
            match outcome {
                Some(ProbeOutcome::Healthy(success)) => {
                    row.healthy = true;
                    row.served_model = Some(success.served_model);
                    row.model_count = Some(success.model_count);
                    row.error = None;
                }
                Some(ProbeOutcome::Refused(refusal)) => row.error = Some(refusal.reason()),
                None => row.error = Some(MISSING),
            }
        }
    }
    rows
}
