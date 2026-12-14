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
use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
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
