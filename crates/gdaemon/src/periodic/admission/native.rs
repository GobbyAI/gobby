use std::collections::{BTreeMap, BTreeSet};

use gobby_core::family::ConfigEpoch;
use gobby_core::recovery_step::RecoverySlot;

use super::{AdmittedGroup, PlanSegment, missing_slot};
use crate::lifecycle::no_worker::{NoWorkerAuthority, mapped_receipts};
use crate::periodic::AdmissionDeps;
use crate::periodic::registry::{BoundStep, GroupOrigin, GroupSpec, Registry, SegmentSpec};

/// Admit complete worker rows from the registry under the current no-worker generation.
pub(crate) fn native_schedule(
    registry: &Registry,
    succeeded: &BTreeSet<RecoverySlot>,
    epoch: Option<&ConfigEpoch>,
    authority: &NoWorkerAuthority,
    deps: AdmissionDeps,
    unsettled: &BTreeSet<usize>,
) -> BTreeMap<usize, AdmittedGroup> {
    let mut rows = BTreeMap::new();
    if !authority.is_current() {
        return rows;
    }
    let generation = authority.generation();
    let specs = registry.groups();
    for (index, spec) in specs.iter().enumerate() {
        if spec.origin != GroupOrigin::WorkerRow || unsettled.contains(&index) {
            continue;
        }
        let withhold = |reason| {
            registry.update(index, Some(generation), |status| {
                status.withheld = Some(reason);
            });
        };
        match missing_slot(spec, succeeded, deps) {
            None => {}
            Some(Some(slot)) => {
                withhold(format!("withheld:{slot:?}"));
                continue;
            }
            Some(None) => continue,
        }
        let Some(epoch) = epoch else {
            withhold("withheld:config_unavailable".to_owned());
            continue;
        };
        let Some(first_run) = spec.native_first_run(epoch) else {
            withhold("withheld:not_built".to_owned());
            continue;
        };
        let plan = match complete_plan(spec, registry) {
            Ok(plan) if !plan.is_empty() => plan,
            Ok(_) => {
                withhold("withheld:not_built".to_owned());
                continue;
            }
            Err(step) => {
                withhold(format!("withheld:no_native_owner:{step}"));
                continue;
            }
        };
        if registry
            .ready(&spec.group)
            .is_some_and(|ready| !ready(generation))
        {
            withhold("withheld:not_ready".to_owned());
            continue;
        }
        rows.insert(
            index,
            AdmittedGroup {
                index,
                first_run,
                plan,
            },
        );
    }

    // A withheld row cannot prove a cohort. A row may link two cohorts, so rebuild
    // eligibility after removing any rows until the admitted set stops shrinking.
    while !rows.is_empty() {
        let previous_count = rows.len();
        let eligible: BTreeSet<_> = specs
            .iter()
            .enumerate()
            .filter_map(|(index, spec)| {
                (!unsettled.contains(&index)
                    && missing_slot(spec, succeeded, deps).is_none()
                    && (spec.origin != GroupOrigin::WorkerRow || rows.contains_key(&index)))
                .then_some(spec.group.as_str())
            })
            .collect();
        rows.retain(|&index, _| {
            let spec = &specs[index];
            if registry.mapped_steps(spec).is_empty()
                || mapped_receipts(registry, spec, succeeded, generation, |member| {
                    eligible.contains(member.group.as_str())
                })
            {
                return true;
            }
            registry.update(index, Some(generation), |status| {
                status.withheld = Some("withheld:owner_binding_unproven".to_owned());
            });
            false
        });
        if rows.len() == previous_count {
            break;
        }
    }
    rows
}

fn complete_plan<'a>(
    spec: &'a GroupSpec,
    registry: &Registry,
) -> Result<Vec<PlanSegment>, &'a str> {
    let mut plan = Vec::with_capacity(spec.segments.len());
    for segment in &spec.segments {
        match segment {
            SegmentSpec::Python { steps } => {
                if let Some(step) = steps.first() {
                    return Err(step);
                }
            }
            SegmentSpec::Native {
                step,
                skip_rest_on_error,
                error_scope,
            } => {
                if !matches!(registry.native(step), Some(BoundStep::Shared(_))) {
                    return Err(step);
                }
                plan.push(PlanSegment::Native {
                    step: step.clone(),
                    skip_rest_on_error: *skip_rest_on_error,
                    error_scope: error_scope.clone(),
                });
            }
        }
    }
    Ok(plan)
}
