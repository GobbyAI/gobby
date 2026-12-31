//! The unhealthy-run sweep's registration (#26965): it takes its step's place in the monitor
//! group's order where the agents family runs Native, and the worker keeps the step elsewhere
//! and on code defaults.

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::bootstrap::RouteBackend;

use super::{HUB_BOOTSTRAP, NODE_BOOTSTRAP, SegmentSpec, lease_home, unused};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};
use crate::periodic::registry::Registry;
use crate::periodic::steps::groups;
use crate::periodic::unhealthy_agents::tests::{Inputs, SweepLease};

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

/// The registered agents route is what opens the family gate of the agents steps: closed on
/// compiled defaults, open under a Native route.
#[test]
fn the_agents_route_opens_the_family_gate() {
    let open = |routes: &BTreeMap<String, RouteBackend>| {
        super::super::native_families(&activation_plan(FAMILIES, routes)).contains("agents")
    };

    assert!(!open(&BTreeMap::new()));
    assert!(open(&BTreeMap::from([(
        "agents".to_owned(),
        RouteBackend::Native
    )])));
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

/// RED 5139 item 4: the cut is active under its id.
#[test]
fn the_sweep_overlays_its_worker_step_on_hubs_and_nodes_under_its_cut() {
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
    assert!(
        (cut.active)(cut.id, &unused()),
        "the cut is active under its id"
    );
}

/// A lease on code defaults has no family context, so the step cannot build and the worker
/// keeps it, even with the agents family Native.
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

/// Binds the sweep's own registration over a lease that gives the step every input, and
/// answers the group's order before the bind beside the bound registry.
fn bind_over_a_full_lease(
    native_families: &BTreeSet<&'static str>,
) -> (Vec<(String, bool)>, Registry) {
    let entry = *registration();
    let lease = SweepLease::new(Inputs::ALL);
    let registry = Registry::new(groups());
    let before = order(&registry);

    super::super::bind_natives(&registry, &[entry], &lease.context(), native_families, true);

    (before, registry)
}

/// RED 5139 item 4: with the agents family Native, the sweep itself takes its step's place
/// and the step leaves the worker's list.
#[test]
fn with_agents_native_the_sweep_takes_its_steps_place_and_leaves_the_workers_list() {
    let (before, registry) = bind_over_a_full_lease(&BTreeSet::from(["agents"]));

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

/// With the agents family left with Python, nothing binds and the worker keeps the step.
#[test]
fn with_agents_left_with_python_the_worker_keeps_the_step() {
    let (before, registry) = bind_over_a_full_lease(&BTreeSet::from(["runtime", "sessions"]));

    assert_eq!(order(&registry), before);
    assert!(registry.native(STEP).is_none());
}
