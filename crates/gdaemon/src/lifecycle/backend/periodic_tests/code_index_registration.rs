//! The code-index registration (#26937, #26944): the maintenance pass overlays its existing
//! worker row, and the sync worker and the edit trigger each declare their own generation
//! group, all gated by the code-index family and the CP-WAVE3-CUT. On code defaults the family
//! is not Native, so a lease binds none of them and nothing of them runs.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_codeindex::jobs::native as code_index;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, LeaseState, config_channel,
};
use gobby_core::write_fence::WriteFence;
use gobby_cron::jobs::CODE_INDEX_PRUNE_HANDLER;

use super::{
    BackendConfig, BackendSupervisor, HUB_BOOTSTRAP, LEASE_DATABASE_URL, NODE_BOOTSTRAP,
    RunnerMode, claim, lease_home,
};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot};
use crate::periodic::natives::{self, NativeEntry};
use crate::periodic::registry::{BindRefused, GroupOrigin, Registry, SegmentSpec};
use crate::periodic::steps::groups;

#[path = "code_index_registration/prune_handoff.rs"]
mod prune_handoff;

fn registration(step: &str) -> &'static NativeEntry {
    let entries: Vec<_> = natives::registered()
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

/// The steps of the two generation groups.
const GENERATION: [&str; 2] = [code_index::SYNC_STEP, code_index::TRIGGER_STEP];

/// A family context that holds everything the two generation steps' constructors read, over
/// a pool that never connects and can be given a local write fence.
fn served(home: &Path, fence: Option<&WriteFence>) -> FamilyContext {
    std::fs::write(
        home.join("machine_id"),
        "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01",
    )
    .expect("the machine id");
    let pool = crate::native_pools::build_serve(LEASE_DATABASE_URL).expect("an unconnected pool");
    if let Some(fence) = fence {
        pool.rebind_fence(fence.clone());
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(EditTrigger::new());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: fence.map(|_| tokio::sync::watch::channel(LeaseState::Active).1),
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// The registry the supervisor's own production lease builds in `mode` under `routes`.
fn production(mode: &str, routes: &BTreeMap<String, RouteBackend>) -> Arc<Registry> {
    let home = lease_home(mode);
    let config = BackendConfig::from_command_json(home.path(), None).expect("the default config");
    let fence = WriteFence::new("code-index-registration-fixture", 1);
    let mut supervisor =
        BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
            .with_native_families(
                &served(home.path(), Some(&fence)),
                &activation_plan(FAMILIES, routes),
            );
    supervisor.fence = Some(fence);
    supervisor.production_lease(false).0
}

/// The generation groups in the registry's table, in order.
fn declared(registry: &Registry) -> Vec<String> {
    let rows = registry.groups().into_iter();
    rows.filter(|row| row.origin == GroupOrigin::GenerationNative)
        .map(|row| row.group)
        .collect()
}

fn native_code_index() -> BTreeMap<String, RouteBackend> {
    BTreeMap::from([(code_index::FAMILY.to_owned(), RouteBackend::Native)])
}

#[test]
fn prune_worker_handoff_matches_the_bound_generation_step() {
    use RouteBackend::{Native, Proxy};

    let fence = WriteFence::new("hourly-prune-fixture", 2);
    let standalone = "datastore_mode: local\nhub: false\n";
    for (mode, index, cron, armed, expected) in [
        (HUB_BOOTSTRAP, Native, Native, true, true),
        (standalone, Native, Native, true, true),
        (NODE_BOOTSTRAP, Native, Native, true, false),
        (HUB_BOOTSTRAP, Proxy, Native, true, false),
        (HUB_BOOTSTRAP, Native, Proxy, true, false),
        (HUB_BOOTSTRAP, Native, Native, false, false),
    ] {
        let home = lease_home(mode);
        let routes = BTreeMap::from([
            (code_index::FAMILY.to_owned(), index),
            ("cron".into(), cron),
        ]);
        let activation = activation_plan(FAMILIES, &routes);
        let authority = armed.then_some(&fence);
        let family = served(home.path(), authority);
        let config = BackendConfig::from_command_json(home.path(), None).expect("fixture config");
        let mut supervisor =
            BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
                .with_native_families(&family, &activation)
                .with_worker_owners(&family, &activation)
                .expect("worker ownership");
        supervisor.fence = authority.cloned();
        let registry = supervisor.production_lease(cron == Native).0;
        let owners = supervisor.owners.as_ref().expect("resolved ownership");
        assert!(
            !owners
                .native_cron_handlers()
                .contains(&CODE_INDEX_PRUNE_HANDLER)
        );
        let bound = registry
            .bound_natives()
            .iter()
            .any(|step| step == "code-index-prune");
        assert_eq!(
            bound, expected,
            "wrong owner for {mode:?}, {index:?}, {cron:?}, armed={armed}"
        );
    }
}

/// The production lease reads the generation list: at the cut a hub binds both groups, and a
/// node binds the sync worker alone. A group joins the table only with its bound step, and
/// its status row with it.
#[test]
fn production_binds_the_generation_groups_at_their_cut() {
    for (mode, expected) in [
        (HUB_BOOTSTRAP, GENERATION.as_slice()),
        (NODE_BOOTSTRAP, &GENERATION[..1]),
    ] {
        let registry = production(mode, &native_code_index());
        let mut bound = registry.bound_natives();
        bound.retain(|step| GENERATION.contains(&step.as_str()));
        assert_eq!(bound, expected, "{mode:?}");
        // Each of the two groups has the name of its one step.
        assert_eq!(declared(&registry), expected, "{mode:?}");
        let statuses = registry.statuses().groups;
        let named: Vec<_> = statuses.iter().map(|status| &status.group).collect();
        let table = registry.groups();
        let rows: Vec<_> = table.iter().map(|row| &row.group).collect();
        assert_eq!(named, rows, "each row keeps its own status ({mode:?})");
    }
}

#[test]
fn code_defaults_bind_no_code_index_step() {
    let families = super::super::native_families(&activation_plan(FAMILIES, &BTreeMap::new()));
    assert!(
        !families.contains(code_index::FAMILY),
        "the code-index family is not Native on code defaults"
    );

    for mode in [HUB_BOOTSTRAP, NODE_BOOTSTRAP] {
        let registry = production(mode, &BTreeMap::new());
        assert!(declared(&registry).is_empty(), "{mode:?}");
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

#[test]
fn a_refused_generation_binding_adds_no_group() {
    let entry = registration(code_index::SYNC_STEP);
    let own = entry.spec.expect("a generation group");
    let probe = || super::probe_native(&super::unused()).expect("a probe step");
    let registry = Registry::new(Vec::new());
    let table = || {
        let statuses = registry.statuses().groups;
        (registry.groups(), statuses.len(), registry.bound_natives())
    };

    let unknown = registry.bind_generation(own(), "probe-undeclared", probe());
    assert_eq!(unknown, Err(BindRefused::UnknownStep));
    assert_eq!(table(), (vec![], 0, vec![]));

    assert_eq!(registry.bind_generation(own(), entry.step, probe()), Ok(()));
    let bound = (vec![own()], 1, vec![entry.step.to_owned()]);
    assert_eq!(table(), bound);
    let again = registry.bind_generation(own(), entry.step, probe());
    assert_eq!(again, Err(BindRefused::AlreadyBound));
    assert_eq!(table(), bound);

    registry.close_bindings();
    let trigger = registration(code_index::TRIGGER_STEP);
    let row = (trigger.spec.expect("a generation group"))();
    let late = registry.bind_generation(row, trigger.step, probe());
    assert_eq!(late, Err(BindRefused::Started));
    assert_eq!(table(), bound);
}

/// A cut can claim either generation step, although neither is a step of the inventory.
#[test]
fn the_owner_table_knows_the_generation_steps() {
    const OWNED: OwnerRow = OwnerRow {
        keys: &[
            OwnerKey::PeriodicStep(code_index::SYNC_STEP),
            OwnerKey::PeriodicStep(code_index::TRIGGER_STEP),
        ],
        family: code_index::FAMILY,
        cut: |_| true,
    };
    let owners = OwnerSnapshot::resolve(
        &[OWNED],
        &activation_plan(FAMILIES, &native_code_index()),
        &FamilyContext::unconfigured(),
    )
    .expect("both step ids are known");
    for step in GENERATION {
        assert!(owners.native_owns(OwnerKey::PeriodicStep(step)), "{step}");
    }
}
