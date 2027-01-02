use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::FamilyContext;

use gobby_core::family::lifecycle::{ActivationEntry, HookError};

use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryProgress, RecoverySlot, Registration, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::{BoxFut, RouteFamily};

use serde_json::{Value, json};

use super::BackendSupervisor;
use super::tests::rust_mode_supervisor;
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerRow, OwnerSnapshot};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::recovery::{SlotOwner, SlotSpec};
use crate::lifecycle::services::{LifespanEntry, StartEntry, run_worker_start};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{CONTENT_STEPS, INIT_PHASES, WorkerSession};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError, initialize_phases};
use crate::startup::progress::StartupProgress;

const GENERATION: u64 = 7;
const TRACE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/worker_owner_trace.json",
));
const FAMILY: &str = "owner-probe";

struct ProbeFamily;

impl RouteFamily<()> for ProbeFamily {
    fn name(&self) -> &'static str {
        FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<()> {
        axum::Router::new()
    }
}

fn activation(backend: RouteBackend) -> [ActivationEntry<()>; 1] {
    [ActivationEntry {
        family: &ProbeFamily,
        backend,
    }]
}

async fn startup_trace(supervisor: &BackendSupervisor) -> anyhow::Result<Value> {
    let initialize = INIT_PHASES.iter().enumerate().map(|(index, phase)| {
        json!({
            "phase": phase,
            "status": "ready",
            "next_phase": INIT_PHASES.get(index + 1),
            "message": null,
            "error_type": null,
        })
    });
    let starts = supervisor.service_list().iter().map(|entry| {
        let result = match entry {
            StartEntry::HttpServe => json!({"bound": true}),
            StartEntry::CodeIndexBm25 => json!(true),
            _ => Value::Null,
        };
        json!({"entry": entry.name(), "ran": true, "result": result})
    });
    let replies = initialize.chain(starts).enumerate().map(|(index, result)| {
        Ok(json!({
            "protocol_version": 1,
            "generation": GENERATION,
            "operation_id": format!("{GENERATION}:{}", index + 1),
            "result": result,
        })
        .to_string()
        .into_bytes())
    });
    let mut channel = ScriptedChannel::replying(replies);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero fixture generation");
    let progress = StartupProgress::new();
    initialize_phases(&mut channel, &mut session, CONTENT_STEPS, &progress)
        .await
        .expect("the scripted worker initializes");
    run_worker_start(
        &mut channel,
        &mut session,
        supervisor.service_list(),
        supervisor.lifespan_list(),
        None,
        &progress,
        &|| {},
    )
    .await
    .expect("the scripted worker completes startup");

    let requests = channel
        .requests
        .iter()
        .map(|request| serde_json::from_slice::<Value>(request))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!(requests))
}

#[tokio::test]
async fn proxy_compare_owner_trace_matches_record() -> anyhow::Result<()> {
    let expected: Value = serde_json::from_str(TRACE)?;
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        let home = tempfile::tempdir()?;
        let ctx = FamilyContext::unconfigured();
        let entries = activation(backend);

        let supervisor = rust_mode_supervisor(&home)
            .with_native_families(&ctx, &entries)
            .with_owner_table(&[STARTUP_CUT], &entries, &ctx)
            .expect("valid dormant startup cut");

        assert_eq!(startup_trace(&supervisor).await?, expected, "{backend:?}");
    }
    Ok(())
}

fn active_cut(_ctx: &FamilyContext) -> bool {
    true
}

fn inactive_cut(_ctx: &FamilyContext) -> bool {
    false
}

const fn claim(keys: &'static [OwnerKey]) -> OwnerRow {
    OwnerRow {
        keys,
        family: FAMILY,
        cut: active_cut,
    }
}

const STARTUP_CUT: OwnerRow = claim(&[
    OwnerKey::Start(StartEntry::ExpansionCleanup),
    OwnerKey::Lifespan(LifespanEntry::SessionLivenessMonitor),
]);

#[tokio::test]
async fn native_service_and_lifespan_leave_original_order_intact() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = FamilyContext::unconfigured();
    let entries = activation(RouteBackend::Native);
    let supervisor = rust_mode_supervisor(&home)
        .with_native_families(&ctx, &entries)
        .with_owner_table(&[STARTUP_CUT], &entries, &ctx)
        .expect("the startup cut has valid keys");
    let mut expected: Vec<Value> = serde_json::from_str(TRACE)?;
    expected.retain(|request| request["body"]["op"] != "services.start.expansion_cleanup");
    for (index, request) in expected.iter_mut().enumerate() {
        request["operation_id"] = json!(format!("{GENERATION}:{}", index + 1));
        if request["body"]["op"] == "services.start.http_serve" {
            request["body"]["params"]["lifespan"] = json!([
                "pending_interaction_expire",
                "interactive_attention_monitor"
            ]);
        }
    }
    assert_eq!(startup_trace(&supervisor).await?, json!(expected));
    Ok(())
}

/// The production table's worker start requests with the AI family on `backend`.
async fn ai_startup_trace(backend: RouteBackend) -> anyhow::Result<Value> {
    let home = tempfile::tempdir()?;
    let ctx = FamilyContext::unconfigured();
    let entries = [ActivationEntry::<()> {
        family: &gobby_ai::AI,
        backend,
    }];
    let supervisor = rust_mode_supervisor(&home)
        .with_native_families(&ctx, &entries)
        .with_owner_table(OWNER_TABLE, &entries, &ctx)?;
    startup_trace(&supervisor).await
}

#[tokio::test]
async fn native_ai_retires_only_the_worker_endpoint_health_start() -> anyhow::Result<()> {
    let mut expected: Vec<Value> = serde_json::from_str(TRACE)?;
    let recorded = expected.len();
    expected.retain(|request| request["body"]["op"] != "services.start.generation_endpoint_health");
    assert_eq!(
        expected.len() + 1,
        recorded,
        "the record starts endpoint health once"
    );
    for (index, request) in expected.iter_mut().enumerate() {
        request["operation_id"] = json!(format!("{GENERATION}:{}", index + 1));
    }
    assert_eq!(
        ai_startup_trace(RouteBackend::Native).await?,
        json!(expected)
    );
    Ok(())
}

#[tokio::test]
async fn proxy_and_compare_ai_keep_the_worker_endpoint_health_start() -> anyhow::Result<()> {
    let expected: Value = serde_json::from_str(TRACE)?;
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        assert_eq!(ai_startup_trace(backend).await?, expected, "{backend:?}");
    }
    Ok(())
}

fn table_refused(table: &[OwnerRow]) -> bool {
    let home = tempfile::tempdir().expect("a temporary home");
    rust_mode_supervisor(&home)
        .with_owner_table(
            table,
            &activation(RouteBackend::Native),
            &FamilyContext::unconfigured(),
        )
        .is_err()
}

#[test]
fn mandatory_worker_entry_cannot_be_claimed() {
    assert!(table_refused(&[claim(&[OwnerKey::Start(
        StartEntry::HttpServe
    )])]));
}

#[test]
fn unknown_owner_key_refuses_before_spawn() {
    assert!(table_refused(&[claim(&[OwnerKey::PeriodicStep(
        "unknown-owner-probe"
    )])]));
}

#[test]
fn duplicate_owner_claim_refuses_before_spawn() {
    assert!(table_refused(&[STARTUP_CUT, STARTUP_CUT]));
}

#[test]
fn partial_owner_cohort_refuses_before_spawn() {
    assert!(table_refused(&[claim(&[OwnerKey::Recovery(
        RecoverySlot::PendingInteractionExpire
    )])]));
}

#[test]
fn split_cross_entry_readiness_refuses_before_spawn() {
    assert!(table_refused(&[
        claim(&[OwnerKey::Start(StartEntry::CodeIndexBm25)]),
        claim(&[OwnerKey::Start(StartEntry::CodeIndexTasks)]),
    ]));
}

const RECOVERY_SLOT: RecoverySlot = RecoverySlot::WorktreeDeleteRecovery;
const RECOVERY_OP: &str = "recovery.worktree_delete_recovery";
const RECOVERY_ORDER: &[SlotSpec] = &[SlotSpec {
    slot: RECOVERY_SLOT,
    python_op: Some(RECOVERY_OP),
    owner: SlotOwner::R3,
    census: &[],
    hub_only: false,
    node_only: false,
}];

#[derive(Default)]
struct RecoveryProbe(AtomicUsize);

impl NativeRecoveryStep for RecoveryProbe {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(StepOutput::Done)
        })
    }
}

impl RecoveryProbe {
    fn registration(self: &Arc<Self>, family: &'static str, slot: RecoverySlot) -> Registration {
        Registration {
            family,
            slot,
            timing: StepTiming::EveryStart,
            step: self.clone(),
        }
    }
}

async fn recovery_trace(
    backend: RouteBackend,
    cut: fn(&FamilyContext) -> bool,
    registrations: Vec<Registration>,
) -> anyhow::Result<(Vec<Value>, bool)> {
    let home = tempfile::tempdir()?;
    let ctx = FamilyContext::unconfigured();
    let entries = activation(backend);
    let progress = RecoveryProgress::new();
    let driver = Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        registrations,
        Vec::new(),
        ctx.clone(),
        progress.clone(),
        RunMode::Standalone,
        0,
    ));
    let row = OwnerRow {
        cut,
        ..claim(&[OwnerKey::Recovery(RECOVERY_SLOT)])
    };
    let supervisor = rust_mode_supervisor(&home)
        .with_native_families(&ctx, &entries)
        .with_owner_table(&[row], &entries, &ctx)
        .expect("the recovery cut has a valid slot")
        .with_recovery(driver);
    let driver = supervisor.recovery_driver().expect("the recovery driver");
    let mut channel = ScriptedChannel::replying([Ok(json!({
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": format!("{GENERATION}:1"),
        "result": null,
    })
    .to_string()
    .into_bytes())]);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero fixture generation");
    let outcome = driver
        .run_order(
            &mut channel,
            &mut session,
            driver.round(),
            0,
            &StartupProgress::new(),
        )
        .await;
    // The fixture ends after one slot, before the hook barrier.
    assert!(
        matches!(
            outcome,
            Err(WorkerStartError::Recovery {
                cause: RecoveryFailure::BarrierIncomplete,
                ..
            })
        ),
        "{outcome:?}"
    );
    let ops = channel
        .requests
        .iter()
        .map(|request| serde_json::from_slice::<Value>(request).map(|frame| frame["body"].clone()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((ops, progress.current().succeeded.contains(&RECOVERY_SLOT)))
}

#[tokio::test]
async fn stale_once_done_does_not_prove_current_skip() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = FamilyContext::unconfigured();
    let probe = Arc::new(RecoveryProbe::default());
    let row = StartupProgress::new();
    let driver = Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        vec![Registration {
            timing: StepTiming::OncePerProcess,
            ..probe.registration(FAMILY, RECOVERY_SLOT)
        }],
        Vec::new(),
        ctx.clone(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        0,
    ));
    let supervisor = rust_mode_supervisor(&home)
        .with_service_list(&[StartEntry::HttpServe])
        .with_owner_table(
            &[claim(&[
                OwnerKey::Recovery(RECOVERY_SLOT),
                OwnerKey::Lifespan(LifespanEntry::SessionLivenessMonitor),
            ])],
            &activation(RouteBackend::Native),
            &ctx,
        )?
        .with_recovery(Arc::clone(&driver));

    let mut succeeded = Vec::new();
    for bound in [true, false, true] {
        let round = driver.begin_round(&row);
        driver.note_spawned();
        let generation = round.n;
        let mut session = WorkerSession::new(generation).expect("nonzero fixture generation");
        if bound {
            let mut channel = ScriptedChannel::replying([Ok(json!({
                "protocol_version": 1,
                "generation": generation,
                "operation_id": format!("{generation}:1"),
                "result": {"entry": "http_serve", "ran": true, "result": {"bound": true}},
            })
            .to_string()
            .into_bytes())]);
            let result = run_worker_start(
                &mut channel,
                &mut session,
                supervisor.service_list(),
                supervisor.lifespan_list(),
                Some(&driver),
                &row,
                &|| {},
            )
            .await;
            assert!(matches!(
                result,
                Err(WorkerStartError::Recovery {
                    cause: RecoveryFailure::BarrierIncomplete,
                    ..
                })
            ));
            let start: Value = serde_json::from_slice(&channel.requests[0])?;
            assert_eq!(
                start["body"]["params"]["lifespan"],
                json!([
                    "pending_interaction_expire",
                    "interactive_attention_monitor"
                ])
            );
        } else {
            let mut channel = ScriptedChannel::default();
            let _ = driver
                .run_order(&mut channel, &mut session, round, 0, &row)
                .await;
            assert!(channel.requests.is_empty());
        }
        succeeded.push(driver.succeeded().contains(&RECOVERY_SLOT));
        driver.note_child_exited(&row);
        driver.note_worker_reaped();
    }

    assert_eq!(
        probe.0.load(Ordering::Relaxed),
        1,
        "the native effect is once per process"
    );
    assert_eq!(
        succeeded,
        [true, false, true],
        "the once-done result needs a current skip before it can publish success"
    );
    Ok(())
}

#[tokio::test]
async fn native_recovery_binding_must_match_family_and_slot() -> anyhow::Result<()> {
    let wrong_family = Arc::new(RecoveryProbe::default());
    let wrong_slot = Arc::new(RecoveryProbe::default());
    let (worker, succeeded) = recovery_trace(
        RouteBackend::Native,
        active_cut,
        vec![
            wrong_family.registration("other-probe", RECOVERY_SLOT),
            wrong_slot.registration(FAMILY, RecoverySlot::MemoryDreamReconcile),
        ],
    )
    .await?;
    assert_eq!(
        (
            wrong_family.0.load(Ordering::Relaxed),
            wrong_slot.0.load(Ordering::Relaxed),
            worker,
            succeeded
        ),
        (0, 0, Vec::new(), false),
    );
    let matching = Arc::new(RecoveryProbe::default());
    let (worker, succeeded) = recovery_trace(
        RouteBackend::Native,
        active_cut,
        vec![
            wrong_family.registration("other-probe", RECOVERY_SLOT),
            matching.registration(FAMILY, RECOVERY_SLOT),
        ],
    )
    .await?;
    assert_eq!(
        (
            wrong_family.0.load(Ordering::Relaxed),
            matching.0.load(Ordering::Relaxed),
            worker,
            succeeded
        ),
        (0, 1, Vec::new(), true)
    );
    Ok(())
}

#[tokio::test]
async fn proxy_compare_and_inactive_cut_keep_python_owner() -> anyhow::Result<()> {
    let probe = Arc::new(RecoveryProbe::default());
    let mut observed = Vec::new();
    for (backend, cut) in [
        (
            RouteBackend::Proxy,
            active_cut as fn(&FamilyContext) -> bool,
        ),
        (RouteBackend::Compare, active_cut),
        (RouteBackend::Native, inactive_cut),
    ] {
        observed.push(
            recovery_trace(
                backend,
                cut,
                vec![probe.registration(FAMILY, RECOVERY_SLOT)],
            )
            .await?,
        );
    }
    assert_eq!(
        (probe.0.load(Ordering::Relaxed), observed),
        (
            0,
            vec![(vec![json!({"op": RECOVERY_OP, "params": {}})], true); 3]
        ),
    );
    Ok(())
}

async fn cron_initialize_trace(
    supervisor: &BackendSupervisor,
    final_reply: Result<(u64, &str), crate::lifecycle::worker_handshake::ChannelError>,
) -> anyhow::Result<(Value, Option<u64>, Result<(), WorkerStartError>)> {
    let replies = INIT_PHASES.iter().enumerate().map(|(index, phase)| {
        let next = INIT_PHASES.get(index + 1);
        let (generation, status) = if next.is_some() {
            (GENERATION, "ready")
        } else {
            final_reply?
        };
        Ok(json!({
            "protocol_version": 1,
            "generation": generation,
            "operation_id": format!("{generation}:{}", index + 1),
            "result": {
                "phase": phase,
                "status": status,
                "next_phase": next,
                "message": (status == "refused").then_some("refused owner member"),
                "error_type": null,
            }
        })
        .to_string()
        .into_bytes())
    });
    let mut channel = ScriptedChannel::replying(replies);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero fixture generation");
    let outcome = supervisor
        .initialize_worker(&mut channel, &mut session, &StartupProgress::new())
        .await;
    let frame: Value = serde_json::from_slice(channel.requests.last().expect("phase request"))?;
    Ok((
        frame["body"].clone(),
        session.cron_install_generation(),
        outcome,
    ))
}

#[tokio::test]
async fn cron_install_proof_needs_same_generation_ready_reply() -> anyhow::Result<()> {
    use crate::lifecycle::worker_handshake::ChannelError;

    const HANDLER: &str = "synthetic-cron-owner";
    let empty_home = tempfile::tempdir()?;
    let active_home = tempfile::tempdir()?;
    let ctx = FamilyContext::unconfigured();
    let entries = activation(RouteBackend::Native);
    let make_supervisor = |home, rows| {
        rust_mode_supervisor(home)
            .with_native_families(&ctx, &entries)
            .with_owner_table(rows, &entries, &ctx)
    };
    let empty = make_supervisor(&empty_home, &[])?;
    let (body, installed, result) =
        cron_initialize_trace(&empty, Ok((GENERATION, "ready"))).await?;
    assert!(result.is_ok());
    assert!(body.get("native_cron_handlers").is_none());
    assert_eq!(installed, None);

    let active = make_supervisor(&active_home, &[claim(&[OwnerKey::CronHandler(HANDLER)])])?;
    for reply in [
        Ok((GENERATION, "refused")),
        Err(ChannelError),
        Ok((GENERATION - 1, "ready")),
    ] {
        let (_, installed, result) = cron_initialize_trace(&active, reply).await?;
        assert!(result.is_err(), "the runtime-services phase must fail");
        assert_eq!(installed, None);
    }
    let (body, installed, result) =
        cron_initialize_trace(&active, Ok((GENERATION, "ready"))).await?;
    assert!(result.is_ok());
    assert_eq!(
        (body["native_cron_handlers"].clone(), installed),
        (json!([HANDLER]), Some(GENERATION))
    );
    Ok(())
}

// #27031 (pair 5318/5319): the web-chat start's dormant claim on the startup expiry cohort.

const EXPIRY_COHORT: [OwnerKey; 2] = [
    OwnerKey::Lifespan(LifespanEntry::PendingInteractionExpire),
    OwnerKey::Recovery(RecoverySlot::PendingInteractionExpire),
];

fn chat_native() -> [ActivationEntry<Arc<FamilyContext>>; 1] {
    [ActivationEntry {
        family: &gobby_chat::CHAT,
        backend: RouteBackend::Native,
    }]
}

/// The production table with every cut forced active, as a fixture.
fn forced_active() -> Vec<OwnerRow> {
    OWNER_TABLE
        .iter()
        .map(|row| OwnerRow {
            keys: row.keys,
            family: row.family,
            cut: |_| true,
        })
        .collect()
}

#[test]
fn every_periodic_owner_names_a_registered_step() {
    use crate::periodic::{natives, steps};

    let cron_groups = steps::groups();
    let registered: std::collections::BTreeSet<_> = natives::registered()
        .map(|entry| entry.step)
        .chain(
            cron_groups
                .iter()
                .filter_map(|group| crate::cron_runtime::legacy_periodic_step(&group.group)),
        )
        .collect();
    for row in OWNER_TABLE {
        for &key in row.keys {
            if let OwnerKey::PeriodicStep(step) = key {
                assert!(
                    registered.contains(step),
                    "{} owns unregistered periodic step {step}",
                    row.family,
                );
            }
        }
    }
}

#[test]
fn mcp_keepalive_can_prove_its_binding_without_a_worker() -> anyhow::Result<()> {
    let activation = [ActivationEntry {
        family: &crate::mcp::operations::MCP_OPERATIONS,
        backend: RouteBackend::Native,
    }];
    let context = FamilyContext::unconfigured();
    let startup = OwnerKey::Start(StartEntry::McpConnections);
    let step = "oauth-keepalive";
    let periodic = OwnerKey::PeriodicStep(step);
    let dormant = OwnerSnapshot::resolve(OWNER_TABLE, &activation, &context)?;
    assert!(!dormant.native_owns(startup));
    assert!(!dormant.native_owns(periodic));

    let active = OwnerSnapshot::resolve(&forced_active(), &activation, &context)?;
    assert!(active.native_owns(startup));
    assert!(active.native_owns(periodic));
    assert!(!active.no_worker_cohort_proven(step, &Default::default(), &|_| false));
    assert!(active.no_worker_cohort_proven(step, &Default::default(), &|id| id == step));
    Ok(())
}

#[test]
fn production_cron_selects_the_whole_scheduler_cohort_only_on_native() -> anyhow::Result<()> {
    let cron: &'static dyn RouteFamily<()> = &gobby_cron::family::CRON;
    let context = FamilyContext::unconfigured();
    let table = forced_active();
    let keys = [
        OwnerKey::Recovery(RecoverySlot::CronScheduler),
        OwnerKey::PeriodicStep("check-due-jobs"),
        OwnerKey::PeriodicStep("run-history-cleanup"),
    ];
    for (backend, native) in [
        (cron.default_backend(), false),
        (RouteBackend::Proxy, false),
        (RouteBackend::Compare, false),
        (RouteBackend::Native, true),
    ] {
        let owners = OwnerSnapshot::resolve(
            &table,
            &[ActivationEntry {
                family: cron,
                backend,
            }],
            &context,
        )?;
        for key in keys {
            assert_eq!(owners.native_owns(key), native, "{backend:?}: {key:?}");
        }
    }
    let owners = OwnerSnapshot::resolve(
        OWNER_TABLE,
        &[ActivationEntry {
            family: cron,
            backend: RouteBackend::Native,
        }],
        &context,
    )?;
    for key in keys {
        assert!(
            owners.native_owns(key),
            "Native must reserve {key:?} even when unbound"
        );
    }
    assert!(
        !owners
            .native_cron_handlers()
            .contains(&"projects:purge-expired")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn native_cron_degrades_on_missing_pool_or_invalid_machine() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let activation = [ActivationEntry::<()> {
        family: &gobby_cron::family::CRON,
        backend: RouteBackend::Native,
    }];
    let machine = uuid::Uuid::new_v4().to_string();
    for (id, reason) in [
        (None, "native_cron_invalid_machine"),
        (Some("invalid"), "native_cron_invalid_machine"),
        (Some(machine.as_str()), "native_cron_missing_pool"),
    ] {
        let ctx = FamilyContext::unconfigured();
        let supervisor = rust_mode_supervisor(&home).with_worker_owners(&ctx, &activation)?;
        let supervisor =
            crate::cron_runtime::bind_production(supervisor, &ctx, &activation, id, None);
        assert!(ctx.degraded().contains("cron"));
        assert!(ctx.degraded().contains(reason));
        let owners = supervisor.owners.as_ref().expect("worker ownership");
        for key in [
            OwnerKey::Recovery(RecoverySlot::CronScheduler),
            OwnerKey::PeriodicStep("check-due-jobs"),
            OwnerKey::PeriodicStep("run-history-cleanup"),
        ] {
            assert!(owners.native_owns(key));
        }
    }
    Ok(())
}

/// Row 11: one production row claims the whole cohort for the chat family, and the table
/// validates.
#[test]
fn owner_table_claims_whole_pending_interaction_cohort() {
    let row = OWNER_TABLE
        .iter()
        .find(|row| row.keys.contains(&EXPIRY_COHORT[1]))
        .expect("the owner table claims the pending interaction cohort");
    let mut keys = row.keys.to_vec();
    keys.sort_by_key(|key| format!("{key:?}"));
    let mut wanted = EXPIRY_COHORT.to_vec();
    wanted.sort_by_key(|key| format!("{key:?}"));
    assert_eq!(keys, wanted);
    assert_eq!(row.family, "chat");
    assert!(
        !table_refused(OWNER_TABLE),
        "the production table validates"
    );
}

/// Row 12: at this head the cut is inactive, so the worker keeps the expiry even with chat
/// Native.
#[test]
fn pending_interaction_cut_inactive_keeps_worker_expiry() {
    let owners =
        OwnerSnapshot::resolve(OWNER_TABLE, &chat_native(), &FamilyContext::unconfigured())
            .expect("the production table validates");
    for key in EXPIRY_COHORT {
        assert!(!owners.native_owns(key), "{key:?} stays the worker's");
    }
}

/// Row 13: with the production row's cut active and chat Native both keys move together.
#[test]
fn pending_interaction_cut_active_moves_both_keys_native() {
    let rows = forced_active();
    assert!(
        rows.iter().any(|row| row.keys.contains(&EXPIRY_COHORT[1])),
        "the owner table claims the pending interaction cohort"
    );
    let owners = OwnerSnapshot::resolve(&rows, &chat_native(), &FamilyContext::unconfigured())
        .expect("the production table validates");
    for key in EXPIRY_COHORT {
        assert!(owners.native_owns(key), "{key:?} moves native");
    }
}

/// Row 14: the worker's web_chat_runtime start entry stays the worker's, active cut or not.
#[test]
fn start_web_chat_runtime_stays_worker_owned() {
    let owners = OwnerSnapshot::resolve(
        &forced_active(),
        &chat_native(),
        &FamilyContext::unconfigured(),
    )
    .expect("the production table validates");
    assert!(!owners.native_owns(OwnerKey::Start(StartEntry::WebChatRuntime)));
}

// #26007 P3: the memory family's dormant claim on the interrupted dream run reconcile.

const DREAM_RECONCILE: OwnerKey = OwnerKey::Recovery(RecoverySlot::MemoryDreamReconcile);

#[test]
fn duplicate_memory_recovery_owner_is_refused_before_worker_start() {
    // front_door.routes.memory and compiled MCP keys select routes and tools.
    // Neither can supply duplicate owner rows. Inject that inconsistency at the
    // same ownership seam the supervisor uses before spawning a worker.
    let row = OwnerRow {
        family: "memory",
        cut: active_cut,
        keys: &[DREAM_RECONCILE],
    };
    let duplicate = OwnerRow { ..row };
    let home = tempfile::tempdir().expect("isolated supervisor home");
    let refused = rust_mode_supervisor(&home).with_owner_table(
        &[row, duplicate],
        &memory_activation(RouteBackend::Native),
        &FamilyContext::unconfigured(),
    );
    match refused {
        Err(error) => assert!(error.to_string().contains("duplicate key"), "{error}"),
        Ok(_) => panic!("front_door.routes.memory accepted duplicate recovery owners"),
    }
}

fn memory_activation(backend: RouteBackend) -> [ActivationEntry<()>; 1] {
    [ActivationEntry {
        family: &gobby_memory::MEMORY,
        backend,
    }]
}

#[test]
fn owner_table_claims_the_dream_reconcile_for_memory() {
    let row = OWNER_TABLE
        .iter()
        .find(|row| row.keys.contains(&DREAM_RECONCILE))
        .expect("the owner table claims the dream reconcile");
    assert_eq!(row.keys, [DREAM_RECONCILE]);
    assert_eq!(row.family, "memory");
}

#[tokio::test]
async fn the_dream_reconcile_cut_requires_native_memory_http() -> anyhow::Result<()> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use gobby_core::admission::{Admission, Caller};
    use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};
    use tower_service::Service;

    use crate::mcp::registry_hook::ServeMemory;

    let slot = RecoverySlot::MemoryDreamReconcile;
    let order = crate::lifecycle::recovery::RECOVERY_ORDER
        .iter()
        .find(|entry| entry.slot == slot)
        .expect("the production recovery order includes the dream reconcile");
    let probe = Arc::new(RecoveryProbe::default());
    for (backend, http_native, registered, native) in [
        (RouteBackend::Proxy, true, true, false),
        (RouteBackend::Compare, true, true, false),
        (RouteBackend::Native, false, false, false),
        (RouteBackend::Native, true, true, true),
        (RouteBackend::Native, true, false, true),
    ] {
        let memory = Box::leak(Box::new(gobby_memory::MemoryFamily::serve_records(
            http_native,
        )));
        let entries = [ActivationEntry::<()> {
            family: memory,
            backend,
        }];
        let mut extensions = Extensions::new();
        extensions.insert(ServeMemory(memory));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: Default::default(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let owners = OwnerSnapshot::resolve(OWNER_TABLE, &entries, &ctx)?;
        assert_eq!(owners.native_owns(DREAM_RECONCILE), native, "{backend:?}");
        if !native {
            continue;
        }

        let progress = RecoveryProgress::new();
        let driver = RecoveryDriver::new(
            std::slice::from_ref(order),
            registered
                .then(|| probe.registration("memory", slot))
                .into_iter()
                .collect(),
            Vec::new(),
            ctx,
            progress.clone(),
            RunMode::Standalone,
            0,
        );
        driver.install_owners(Arc::new(owners));
        let mut channel = ScriptedChannel::replying([]);
        let mut session = WorkerSession::new(GENERATION).expect("a nonzero fixture generation");
        let outcome = driver
            .run_order(
                &mut channel,
                &mut session,
                driver.round(),
                0,
                &StartupProgress::new(),
            )
            .await;
        assert!(
            matches!(
                outcome,
                Err(WorkerStartError::Recovery {
                    cause: RecoveryFailure::BarrierIncomplete,
                    ..
                })
            ),
            "the single-slot order ends before the barrier: {outcome:?}"
        );
        assert!(
            channel.requests.is_empty(),
            "native ownership excludes Python"
        );
        assert_eq!(progress.current().succeeded.contains(&slot), registered);
        assert_eq!(progress.current().failed.contains(&slot), !registered);
        if !registered {
            let request = Request::post("/memory/dream")
                .header("content-type", "application/json")
                .extension(Admission::Admitted(Caller::BreakGlass))
                .body(Body::from(r#"{"dry_run":true}"#))?;
            let (parts, body) = request.into_parts();
            let family = entries[0].family;
            assert!(
                family.claims(&parts),
                "failed recovery must retain the native claim"
            );
            let reply = family
                .router()
                .call(Request::from_parts(parts, body))
                .await?;
            assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = to_bytes(reply.into_body(), 1024).await?;
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?,
                json!({"detail": "memory dream coordinator is unavailable"}),
            );
        }
    }
    assert_eq!(probe.0.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn an_active_dream_reconcile_cut_moves_only_a_native_selection() {
    for (backend, native) in [
        (RouteBackend::Proxy, false),
        (RouteBackend::Compare, false),
        (RouteBackend::Native, true),
    ] {
        let owners = OwnerSnapshot::resolve(
            &forced_active(),
            &memory_activation(backend),
            &FamilyContext::unconfigured(),
        )
        .expect("the production table validates");
        assert_eq!(owners.native_owns(DREAM_RECONCILE), native, "{backend:?}");
    }
}

#[test]
#[cfg(unix)]
fn nightly_dream_cron_ownership_requires_native_cron_and_memory_http() -> anyhow::Result<()> {
    use crate::cron_runtime::memory_dream::HANDLER;
    use crate::mcp::registry_hook::ServeMemory;
    use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};

    for (cron_backend, http_native, expected) in [
        (RouteBackend::Proxy, true, false),
        (RouteBackend::Native, false, false),
        (RouteBackend::Native, true, true),
    ] {
        let memory = Box::leak(Box::new(gobby_memory::MemoryFamily::serve_records(
            http_native,
        )));
        let mut extensions = Extensions::new();
        extensions.insert(ServeMemory(memory));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: Default::default(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let entries = [
            ActivationEntry::<()> {
                family: memory,
                backend: RouteBackend::Native,
            },
            ActivationEntry {
                family: &gobby_cron::family::CRON,
                backend: cron_backend,
            },
        ];
        let owners = OwnerSnapshot::resolve(OWNER_TABLE, &entries, &ctx)?;
        assert_eq!(
            owners.native_cron_handlers().contains(&HANDLER),
            expected,
            "cron {cron_backend:?}, native Memory HTTP {http_native}"
        );
    }
    Ok(())
}

#[test]
fn production_cron_inventory_declares_nightly_repair_and_workspace_handlers() {
    for handler in ["code-index:nightly-repair", "agent.workspaces"] {
        let key = OwnerKey::CronHandler(handler);
        assert_eq!(
            OWNER_TABLE
                .iter()
                .filter(|row| row.keys.contains(&key))
                .count(),
            1,
            "the production owner table must select exactly one owner for {handler}",
        );
    }
}
