use std::collections::BTreeSet;

use super::{HUB_BOOTSTRAP, NODE_BOOTSTRAP, SegmentSpec, lease_home, unused};
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};

const JOB: &str = "remote-run-reconcile";
const MONITOR: &str = "agent-monitor";
const WORKER_OWNER: &str = "unhealthy-agents";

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
