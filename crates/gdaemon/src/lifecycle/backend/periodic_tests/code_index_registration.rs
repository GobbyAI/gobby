//! The code-index registration (#26937, #26944): the maintenance pass overlays its existing
//! worker row, and the sync worker and the edit trigger each declare their own generation
//! group, all gated by the code-index family and the CP-WAVE3-CUT. On code defaults the family
//! is not Native, so a lease binds none of them and nothing of them runs.

use std::collections::BTreeMap;
use std::time::Duration;

use gobby_codeindex::jobs::native as code_index;

use super::{HUB_BOOTSTRAP, NODE_BOOTSTRAP, lease_home};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};
use crate::periodic::registry::{GroupOrigin, SegmentSpec};
use crate::periodic::steps::groups;

fn registration(step: &str) -> &'static NativeEntry {
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.step == step)
        .collect();
    let [entry] = entries.as_slice() else {
        panic!("expected one {step} registration, got {}", entries.len());
    };
    entry
}

#[test]
fn maintenance_overlays_its_hub_worker_row_behind_the_cut() {
    let entry = registration(code_index::MAINTENANCE_STEP);

    assert_eq!(
        (
            entry.group,
            entry.family,
            entry.hub_only,
            entry.spec.is_none()
        ),
        ("code-index-maintenance", Some("code_index"), true, true)
    );
    assert_eq!(entry.cut.as_ref().map(|cut| cut.id), Some("CP-WAVE3-CUT"));
    let rows: Vec<_> = groups()
        .into_iter()
        .filter(|row| row.group == entry.group)
        .collect();
    let [row] = rows.as_slice() else {
        panic!("expected one maintenance worker row, got {}", rows.len());
    };
    assert_eq!(row.origin, GroupOrigin::WorkerRow);
    assert_eq!(
        row.segments,
        [SegmentSpec::Python {
            steps: vec![code_index::MAINTENANCE_STEP.to_owned()],
        }]
    );
}

#[test]
fn sync_worker_declares_its_own_generation_group_behind_the_cut() {
    let entry = registration(code_index::SYNC_STEP);

    assert_eq!(
        (entry.group, entry.family, entry.hub_only),
        ("code-index-sync-worker", Some("code_index"), false)
    );
    assert_eq!(entry.cut.as_ref().map(|cut| cut.id), Some("CP-WAVE3-CUT"));
    let spec = (entry.spec.expect("a generation group"))();
    assert_eq!(spec.group, entry.group);
    assert_eq!(spec.origin, GroupOrigin::GenerationNative);
    assert_eq!(
        spec.segments,
        [SegmentSpec::Native {
            step: code_index::SYNC_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }]
    );
    assert!(
        groups().iter().all(|row| row.group != entry.group),
        "the worker inventory has no sync row to overlay"
    );
}

/// Hub only: the trigger indexes through the hub's own disk, and only the hub's hook path
/// notifies it.
#[test]
fn edit_trigger_declares_its_own_hub_group_behind_the_cut() {
    let entry = registration(code_index::TRIGGER_STEP);

    assert_eq!(
        (entry.group, entry.family, entry.hub_only),
        ("code-index-edit-trigger", Some("code_index"), true)
    );
    assert_eq!(entry.cut.as_ref().map(|cut| cut.id), Some("CP-WAVE3-CUT"));
    let spec = (entry.spec.expect("a generation group"))();
    assert_eq!(spec.group, entry.group);
    assert_eq!(spec.origin, GroupOrigin::GenerationNative);
    assert!(spec.hub_only, "the group's own row is hub only too");
    assert_eq!(
        (spec.cadence.first_run, spec.cadence.next),
        (Duration::ZERO, Duration::from_secs(5))
    );
    assert_eq!(
        spec.segments,
        [SegmentSpec::Native {
            step: code_index::TRIGGER_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }]
    );
    assert!(
        groups().iter().all(|row| row.group != entry.group),
        "the worker inventory has no trigger row to overlay"
    );
}

#[test]
fn code_defaults_bind_no_code_index_step() {
    let families = super::super::native_families(&activation_plan(FAMILIES, &BTreeMap::new()));
    assert!(
        !families.contains(code_index::FAMILY),
        "the code-index family is not Native on code defaults"
    );

    for mode in [HUB_BOOTSTRAP, NODE_BOOTSTRAP] {
        let home = lease_home(mode);
        let (registry, _deps) = super::super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            None,
            None,
            false,
            None,
        );
        let bound = registry.bound_natives();
        for step in [
            code_index::MAINTENANCE_STEP,
            code_index::SYNC_STEP,
            code_index::TRIGGER_STEP,
        ] {
            assert!(
                !bound.iter().any(|name| name == step),
                "{step} stays unbound on code defaults ({mode:?})"
            );
        }
    }
}
