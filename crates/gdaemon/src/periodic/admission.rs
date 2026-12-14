//! One generation's admission: the slot gates, then `periodic.schedule`.
//!
//! Admission runs as its own task per generation, so the command loop keeps native cadence
//! and detach running while a generation waits here.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gobby_core::recovery_step::RecoverySlot;
use serde_json::Value;

use crate::lifecycle::ownership::OwnerProof;
use crate::periodic::AdmissionDeps;
use crate::periodic::driver::{Backoff, PeriodicRequest, PortError, WorkerPort};
use crate::periodic::registry::{GroupOrigin, GroupSpec, Registry, SegmentSpec};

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
pub(crate) fn missing_slot(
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
/// schedule exchange ends without a usable reply, or when a worker row in the reply
/// disagrees with the advertised bound natives; no group starts then.
pub(crate) async fn admit_generation(
    generation: u64,
    port: &dyn WorkerPort,
    succeeded: &BTreeSet<RecoverySlot>,
    registry: &Registry,
    deps: AdmissionDeps,
    _proof: Option<&OwnerProof>,
) -> Option<Admission> {
    let specs = registry.groups();
    let mut gated = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        if spec.origin != GroupOrigin::WorkerRow {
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

    // The same list goes in the request and into the agreement check below. On a worker row
    // whose ready receipt refuses this generation, the receipt owner's cohort, or the owner
    // alone, is advertised unbound for it.
    let bound = registry.advertised_natives(generation);
    let reply = schedule(generation, port, &bound).await?;
    let Some(built) = parse_schedule(&reply) else {
        tracing::warn!(
            generation,
            "periodic.schedule reply is malformed; no group starts"
        );
        return None;
    };
    if let Some(spec) = specs.iter().find(|spec| {
        spec.origin == GroupOrigin::WorkerRow
            && built
                .get(spec.group.as_str())
                .is_some_and(|(_, kinds)| *kinds != expected_kinds(spec, &bound))
    }) {
        tracing::warn!(
            generation,
            group = %spec.group,
            "schedule_reply_disagrees: the worker's segment plan does not match the \
             advertised bound natives; no group starts"
        );
        return None;
    }

    let mut groups = Vec::new();
    for index in gated {
        let Some(spec) = specs.get(index) else {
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
    bound_natives: &[String],
) -> Option<Value> {
    let mut backoff = Backoff::new();
    loop {
        let request = PeriodicRequest::Schedule {
            generation,
            bound_natives: bound_natives.to_vec(),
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

/// The segment kinds a worker row must have, given the bound natives the request advertised:
/// its ordered steps, each bound one as its own native segment and each run of the others as
/// one Python segment, as the worker partitions the row.
fn expected_kinds(spec: &GroupSpec, bound: &[String]) -> Vec<Option<String>> {
    let mut kinds = Vec::new();
    let steps = spec.segments.iter().flat_map(|segment| match segment {
        SegmentSpec::Python { steps } => steps.as_slice(),
        SegmentSpec::Native { step, .. } => std::slice::from_ref(step),
    });
    for step in steps {
        if bound.contains(step) {
            kinds.push(Some(step.clone()));
        } else if kinds.last() != Some(&None) {
            kinds.push(None);
        }
    }
    kinds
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_schedule;

    #[test]
    fn schedule_rejects_conflicting_duplicate_group() {
        let native = json!({
            "group": "maintenance",
            "first_run_ms": 0,
            "segments": [{"segment": 0, "kind": "native", "step": "sweep"}],
        });
        assert!(parse_schedule(&json!({"groups": [native.clone()]})).is_some());

        let python = json!({
            "group": "maintenance",
            "first_run_ms": 0,
            "segments": [{"segment": 0, "kind": "python"}],
        });
        assert!(parse_schedule(&json!({"groups": [python, native]})).is_none());
    }
}
