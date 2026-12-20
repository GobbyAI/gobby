//! The unhealthy-run sweep's registration (#26965): it takes its step's place in the monitor
//! group's order when its cut is active, and on code defaults the worker keeps the step.

use std::collections::BTreeSet;

use super::{
    HUB_BOOTSTRAP, NODE_BOOTSTRAP, PROBE_CUT, Path, SegmentSpec, fixture_cut_active, lease_home,
    probe_native, unused,
};
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};
use crate::periodic::registry::Registry;
use crate::periodic::steps::groups;

const GROUP: &str = "agent-monitor";
const STEP: &str = "unhealthy-agents";

fn registration() -> &'static NativeEntry {
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.step == STEP)
        .collect();
    let [entry] = entries.as_slice() else {
        panic!("expected one {STEP} registration, got {}", entries.len());
    };
    entry
}

/// The monitor group's steps in order, each with whether a native owner runs it.
fn order(registry: &Registry) -> Vec<(String, bool)> {
    let group = registry
        .groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .expect("the monitor group");
    group
        .segments
        .into_iter()
        .flat_map(|segment| match segment {
            SegmentSpec::Python { steps } => steps.into_iter().map(|step| (step, false)).collect(),
            SegmentSpec::Native { step, .. } => vec![(step, true)],
        })
        .collect()
}

#[test]
fn the_sweep_overlays_its_worker_step_on_hubs_and_nodes_behind_its_own_cut() {
    let entry = registration();

    assert_eq!(
        (
            entry.group,
            entry.family,
            entry.hub_only,
            entry.spec.is_none(),
            entry.cadence.is_none(),
        ),
        (GROUP, Some("agents"), false, true, true)
    );
    let cut = entry.cut.as_ref().expect("a cut of its own");
    assert_eq!(cut.id, "CP-WAVE2-CUT");
    assert!(!(cut.active)(cut.id, &unused()), "the cut is not active");
}

/// The sessions steps share the cut's id and are active under it, so the id alone must not
/// bind the sweep, even with its family Native.
#[test]
fn the_worker_keeps_the_step_on_code_defaults() {
    registration();
    for mode in [HUB_BOOTSTRAP, NODE_BOOTSTRAP] {
        let home = lease_home(mode);
        let (registry, _) = super::super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &BTreeSet::from(["agents", "runtime", "sessions"]),
            None,
            None,
            false,
            None,
        );

        assert!(registry.native(STEP).is_none());
        let steps = order(&registry);
        let owners: Vec<_> = steps.iter().filter(|(step, _)| step == STEP).collect();
        assert_eq!(owners, [&(STEP.to_owned(), false)]);
    }
}

#[test]
fn an_active_cut_puts_the_sweep_in_the_steps_place_and_out_of_the_workers_list() {
    let entry = registration();
    let bound = NativeEntry::existing(
        entry.group,
        entry.step,
        entry.family,
        entry.hub_only,
        probe_native,
    )
    .cut(PROBE_CUT, fixture_cut_active);
    let registry = Registry::new(groups());
    let before = order(&registry);
    let mut context = unused();
    context.home = Path::new("/probe-cut-active");

    super::super::bind_natives(
        &registry,
        &[bound],
        &context,
        &BTreeSet::from(["agents"]),
        true,
    );

    let expected: Vec<_> = before
        .into_iter()
        .map(|(step, native)| {
            let native = native || step == STEP;
            (step, native)
        })
        .collect();
    assert_eq!(order(&registry), expected);
    assert!(registry.native(STEP).is_some());
}
