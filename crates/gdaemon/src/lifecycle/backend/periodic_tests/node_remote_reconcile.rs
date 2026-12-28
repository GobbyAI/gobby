use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::config::{Activation, activation_of, exact_key_default};
use gobby_core::family::ConfigEpoch;
use serde_json::json;

use super::{HUB_BOOTSTRAP, NODE_BOOTSTRAP, SegmentSpec, lease_home, unused};
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};

const JOB: &str = "remote-run-reconcile";
const MONITOR: &str = "agent-monitor";
const WORKER_OWNER: &str = "unhealthy-agents";
const STOP_TIMEOUT: &str = "node_reports.reconcile_stop_timeout_seconds";
const FIRST_RUN: &str = "node_reports.reconcile_initial_delay_seconds";
const INTERVAL: &str = "node_reports.reconcile_interval_seconds";

fn registration() -> &'static NativeEntry {
    let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.step == JOB);
    let entry = entries
        .next()
        .expect("one native remote reconcile registration");
    assert!(
        entries.next().is_none(),
        "one native remote reconcile registration"
    );
    entry
}

#[test]
fn remote_reconcile_registration_is_hub_only_and_dormant_until_wave_five() {
    let entry = registration();

    assert_eq!(entry.group, JOB);
    assert!(entry.hub_only);
    assert!(entry.spec.is_some(), "a lease-owned periodic job");
    let cut = entry.cut.as_ref().expect("an explicit activation cut");
    assert_eq!(cut.id, "CP-WAVE5-CUT");
    assert!(!(cut.active)(cut.id, &unused()));
}

#[test]
fn remote_reconcile_timing_keys_have_matching_defaults_and_activation() {
    for (key, seconds, activation) in [
        (STOP_TIMEOUT, 5, Activation::Live),
        (FIRST_RUN, 5, Activation::RestartRequired),
        (INTERVAL, 30, Activation::Live),
    ] {
        assert_eq!(exact_key_default(key), Some(&json!(seconds)), "{key}");
        assert_eq!(activation_of(key), Some(activation), "{key}");
    }
}

#[test]
fn remote_reconcile_cadence_reads_startup_and_attempt_epochs() {
    let group = registration().spec.expect("native job spec")();
    let defaults = ConfigEpoch::unpublished();
    assert_eq!(
        group.native_first_run(&defaults),
        Some(Duration::from_secs(5))
    );
    assert_eq!(group.native_interval(&defaults), Duration::from_secs(30));

    let startup = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(
            [(FIRST_RUN.into(), json!(0)), (INTERVAL.into(), json!(40))]
                .into_iter()
                .collect(),
        ),
    };
    let next_attempt = ConfigEpoch {
        revision: 2,
        active_values: Arc::new(
            [(FIRST_RUN.into(), json!(0)), (INTERVAL.into(), json!(50))]
                .into_iter()
                .collect(),
        ),
    };
    assert_eq!(group.native_first_run(&startup), Some(Duration::ZERO));
    assert_eq!(group.native_interval(&startup), Duration::from_secs(40));
    assert_eq!(
        group.native_interval(&next_attempt),
        Duration::from_secs(50)
    );
}

#[test]
fn remote_reconcile_defaults_leave_the_existing_worker_owner_alone() {
    let entry = registration();
    let families: BTreeSet<_> = NATIVE_STEPS
        .iter()
        .filter_map(|entry| entry.family)
        .collect();
    for mode in [HUB_BOOTSTRAP, NODE_BOOTSTRAP] {
        let home = lease_home(mode);
        let (registry, _) =
            super::super::daemon_lease(home.path(), &[*entry], &families, None, None, false, None);

        assert!(registry.native(JOB).is_none());
        let groups = registry.groups();
        assert!(groups.iter().all(|group| group.group != JOB));
        let monitor = groups
            .iter()
            .find(|group| group.group == MONITOR)
            .expect("monitor row");
        let worker_owners = monitor
            .segments
            .iter()
            .map(|segment| match segment {
                SegmentSpec::Python { steps } => {
                    steps.iter().filter(|step| *step == WORKER_OWNER).count()
                }
                SegmentSpec::Native { .. } => 0,
            })
            .sum::<usize>();
        assert_eq!(worker_owners, 1);
    }
}
