//! One generation's admission: the slot gates, then `periodic.schedule`.
//!
//! Admission runs as its own task per generation, so the command loop keeps native cadence
//! and detach running while a generation waits here.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gobby_core::recovery_step::RecoverySlot;
use serde_json::Value;

use crate::periodic::AdmissionDeps;
use crate::periodic::driver::{Backoff, PeriodicRequest, PortError, WorkerPort};
use crate::periodic::registry::{GroupSpec, Registry};

/// One segment of a group's plan for the generation, as `periodic.schedule` returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanSegment {
    Python,
    Native {
        step: String,
        skip_rest_on_error: bool,
        error_scope: String,
    },
}

/// A group admitted for the generation, with its first run and segment plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedGroup {
    /// The group's index in the registry's table.
    pub index: usize,
    pub first_run: Duration,
    pub plan: Vec<PlanSegment>,
}

/// The generation's admitted groups, handed to the command loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Admission {
    pub generation: u64,
    pub groups: Vec<AdmittedGroup>,
}

/// The first slot `spec` needs that is missing from `succeeded`. `None` when the group
/// passes its gates; `Some(None)` when the group is not part of this daemon's lease.
fn missing_slot(
    spec: &GroupSpec,
    succeeded: &BTreeSet<RecoverySlot>,
    deps: AdmissionDeps,
) -> Option<Option<RecoverySlot>> {
    if spec.hub_only && !deps.hub {
        return Some(None);
    }
    let slots = match (&spec.node_slots, deps.hub) {
        (Some(node_slots), false) => node_slots,
        _ => &spec.slots,
    };
    slots
        .iter()
        .find(|slot| !succeeded.contains(slot))
        .map(|slot| Some(*slot))
}

/// Admits `generation`: evaluates each op group's slot gates against `succeeded`, sends
/// `periodic.schedule`, and returns the groups the worker built. Returns `None` when the
/// schedule exchange ends without a usable reply; no group starts then.
pub(crate) async fn admit_generation(
    generation: u64,
    port: &dyn WorkerPort,
    succeeded: &BTreeSet<RecoverySlot>,
    registry: &Registry,
    deps: AdmissionDeps,
    gate: Option<(crate::front_door::worker_admission::AdmissionHandle, u64)>,
) -> Option<Admission> {
    if let Some((admission, round)) = gate {
        admission.wait_open(round).await.ok()?;
    }
    let mut gated = Vec::new();
    for (index, spec) in registry.groups().iter().enumerate() {
        if spec.is_native_only() {
            continue;
        }
        match missing_slot(spec, succeeded, deps) {
            None => gated.push(index),
            Some(Some(slot)) => registry.update(index, Some(generation), |status| {
                status.withheld = Some(format!("withheld:{slot:?}"));
            }),
            Some(None) => {}
        }
    }

    let reply = schedule(generation, port, registry.bound_natives()).await?;
    let Some(built) = parse_schedule(&reply) else {
        tracing::warn!(
            generation,
            "periodic.schedule reply is malformed; no group starts"
        );
        return None;
    };

    let mut groups = Vec::new();
    for index in gated {
        let Some(spec) = registry.groups().get(index) else {
            continue;
        };
        match built.get(spec.group.as_str()) {
            Some((first_run, kinds)) => groups.push(AdmittedGroup {
                index,
                first_run: *first_run,
                plan: kinds
                    .iter()
                    .map(|kind| match kind {
                        None => PlanSegment::Python,
                        Some(step) => {
                            let (skip_rest_on_error, error_scope) =
                                spec.native_error_rule(step).unwrap_or((false, "pass"));
                            PlanSegment::Native {
                                step: step.clone(),
                                skip_rest_on_error,
                                error_scope: error_scope.to_owned(),
                            }
                        }
                    })
                    .collect(),
            }),
            None => registry.update(index, Some(generation), |status| {
                status.withheld = Some("withheld:not_built".to_owned());
            }),
        }
    }
    Some(Admission { generation, groups })
}

/// Sends `periodic.schedule`, retrying a full queue at the busy backoff.
async fn schedule(
    generation: u64,
    port: &dyn WorkerPort,
    bound_natives: Vec<String>,
) -> Option<Value> {
    let mut backoff = Backoff::new();
    loop {
        let request = PeriodicRequest::Schedule {
            generation,
            bound_natives: bound_natives.clone(),
        };
        match port.request(request).await {
            Ok(delivered) => return Some(delivered.reply),
            Err(PortError::Busy) => tokio::time::sleep(backoff.next_wait()).await,
            Err(error) => {
                tracing::warn!(
                    generation,
                    ?error,
                    "periodic.schedule failed; no group starts"
                );
                return None;
            }
        }
    }
}

/// Each built group's first run and segment kinds (`None`: Python, `Some(step)`: native),
/// keyed by group name.
type Built = BTreeMap<String, (Duration, Vec<Option<String>>)>;

fn parse_schedule(reply: &Value) -> Option<Built> {
    let mut built = Built::new();
    for group in reply.get("groups")?.as_array()? {
        let name = group.get("group")?.as_str()?;
        let first_run = Duration::from_millis(group.get("first_run_ms")?.as_u64()?);
        let mut kinds = Vec::new();
        for (position, segment) in group.get("segments")?.as_array()?.iter().enumerate() {
            let index = usize::try_from(segment.get("segment")?.as_u64()?).ok()?;
            if index != position {
                return None;
            }
            match segment.get("kind")?.as_str()? {
                "python" => kinds.push(None),
                "native" => kinds.push(Some(segment.get("step")?.as_str()?.to_owned())),
                _ => return None,
            }
        }
        if kinds.is_empty() {
            return None;
        }
        built.insert(name.to_owned(), (first_run, kinds));
    }
    Some(built)
}
