use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_agents::runs::RunReadError;
use gobby_core::bootstrap::RunMode;
use gobby_core::family::lifecycle::{HookError, SpawnKind};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::TransactionError;
use gobby_core::recovery_step::{
    BarrierOutcome, BarrierProvenance, DrainFields, NativeRecoveryStep, RecoveryProgress,
    RecoveryRegistry, RecoverySlot, Registration, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Interrupt, LOCAL, NativeAttentionHost, PROJECT, Rig, UNSETTLED, active_seat, before_restart,
};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::wake_host::install_restart_reconciliation;

const DEPLOYMENT: &str = "restart-reconcile-test";

async fn reconcile_runs(
    rig: &Rig,
    selected: Option<&[Uuid]>,
    excluded: &[Uuid],
) -> Result<(), RunReadError> {
    rig.hub
        .host
        .reconcile_restart_runs(selected, excluded)
        .await
        .map(|_| ())
}

async fn reconcile_sessions(
    rig: &Rig,
    horizon: i64,
    excluded: &[Uuid],
) -> Result<(), TransactionError> {
    rig.hub.host.sweep_restart_sessions(horizon, excluded).await
}

async fn fenced_rig() -> Result<Rig> {
    let rig = Rig::new().await?;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'restart-reconcile-fixture')",
            &[&DEPLOYMENT],
        )
        .await?;
    rig.hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    Ok(rig)
}

#[derive(Debug, PartialEq)]
struct RunState {
    status: String,
    reason: Option<String>,
    metadata: Option<Value>,
    updated_at: DateTime<Utc>,
}

impl RunState {
    fn fenced(&self) -> bool {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("reconciliation_pending"))
            .and_then(Value::as_bool)
            == Some(true)
    }
}

async fn run_state(rig: &Rig, run: Uuid) -> Result<RunState> {
    let row = rig
        .hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT status, terminal_reason, resume_metadata_json, updated_at
             FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok(RunState {
        status: row.try_get(0)?,
        reason: row.try_get(1)?,
        metadata: row.try_get(2)?,
        updated_at: row.try_get(3)?,
    })
}

async fn session_status(rig: &Rig, session: Uuid) -> Result<String> {
    Ok(rig
        .hub
        .pool
        .get()
        .await?
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
        .await?
        .try_get(0)?)
}

async fn terminal_run(rig: &Rig, state: &str, fenced: bool) -> Result<(Uuid, Uuid)> {
    let (run, terminal, parent, child) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    rig.hub
        .session(parent, "active", 0, "terminal", None)
        .await?;
    rig.hub
        .session(child, "active", 1, "terminal", None)
        .await?;
    rig.hub
        .terminal(terminal, LOCAL, PROJECT, state, Some(child))
        .await?;
    let client = rig.hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO agent_runs
                 (id, parent_session_id, child_session_id, machine_id, provider, prompt,
                  status, terminal_id, resume_metadata_json)
             VALUES ($1, $2, $3, $4, 'codex', 'fixture', 'running', $5, $6)",
            &[
                &run,
                &parent,
                &child,
                &LOCAL,
                &terminal,
                &json!({"reconciliation_pending": fenced, "fixture": "preserve"}),
            ],
        )
        .await?;
    client
        .execute(
            "UPDATE terminals SET agent_run_id = $1 WHERE id = $2",
            &[&run, &terminal],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&run, &child],
        )
        .await?;
    Ok((run, terminal))
}

#[tokio::test]
async fn restart_keeps_a_live_terminal_and_clears_only_the_resolved_fence() -> Result<()> {
    let rig = fenced_rig().await?;
    let (live, terminal) = terminal_run(&rig, "live", true).await?;
    let (held, _) = terminal_run(&rig, "live", true).await?;
    let before = run_state(&rig, held).await?;
    reconcile_runs(&rig, Some(&[live, held]), &[held]).await?;
    let recovered = run_state(&rig, live).await?;
    assert_eq!(recovered.status, "running");
    assert!(!recovered.fenced());
    assert_eq!(recovered.metadata.as_ref().unwrap()["fixture"], "preserve");
    assert_eq!(run_state(&rig, held).await?, before);
    let row = rig
        .hub
        .pool
        .get()
        .await?
        .query_one("SELECT terminal_id FROM agent_runs WHERE id = $1", &[&live])
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), terminal);

    reconcile_runs(&rig, Some(&[live, held]), &[held]).await?;
    assert_eq!(run_state(&rig, live).await?, recovered);
    Ok(())
}

#[tokio::test]
async fn restart_parks_an_exited_terminal_once_without_relaunching() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, _) = terminal_run(&rig, "exited", false).await?;
    reconcile_runs(&rig, None, &[]).await?;
    let ended = run_state(&rig, run).await?;
    assert_eq!(ended.status, "cancelled");
    assert_eq!(ended.reason.as_deref(), Some("daemon_stop"));
    reconcile_runs(&rig, None, &[]).await?;
    assert_eq!(run_state(&rig, run).await?, ended);
    let count: i64 = rig
        .hub
        .pool
        .get()
        .await?
        .query_one("SELECT count(*) FROM agent_runs", &[])
        .await?
        .get(0);
    assert_eq!(count, 1);
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn restart_rechecks_only_captured_runs_and_keeps_uncertain_evidence_fenced() -> Result<()> {
    let rig = fenced_rig().await?;
    let (uncertain, terminal) = terminal_run(&rig, "pending", false).await?;
    let (later, _) = terminal_run(&rig, "live", true).await?;
    let later_before = run_state(&rig, later).await?;
    reconcile_runs(&rig, None, &[later]).await?;
    let fenced = run_state(&rig, uncertain).await?;
    assert_eq!(fenced.status, "running");
    assert!(fenced.fenced());
    reconcile_runs(&rig, Some(&[uncertain]), &[]).await?;
    assert_eq!(run_state(&rig, uncertain).await?, fenced);

    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state = 'exited' WHERE id = $1",
            &[&terminal],
        )
        .await?;
    reconcile_runs(&rig, Some(&[uncertain]), &[]).await?;
    assert_eq!(run_state(&rig, uncertain).await?.status, "cancelled");
    assert_eq!(run_state(&rig, later).await?, later_before);
    Ok(())
}

#[tokio::test]
async fn restart_recheck_rotates_past_blocked_fences_and_retries_an_excluded_run() -> Result<()> {
    let rig = fenced_rig().await?;
    let (recoverable, terminal) = terminal_run(&rig, "exited", true).await?;
    let blocked: Vec<_> = (1..=500).map(Uuid::from_u128).collect();
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO agent_runs
                 (id, parent_session_id, machine_id, provider, prompt, status,
                  terminal_id, resume_metadata_json, updated_at)
             SELECT blocked.id, run.parent_session_id, run.machine_id, run.provider, run.prompt,
                    'running', $2, run.resume_metadata_json, '2000-01-01'::timestamptz
             FROM agent_runs run CROSS JOIN unnest($3::uuid[]) AS blocked(id)
             WHERE run.id = $1",
            &[&recoverable, &terminal, &blocked],
        )
        .await?;

    let first = rig.hub.host.fenced_restart_runs().await?;
    assert_eq!(first, blocked);
    reconcile_runs(&rig, Some(&first), &[]).await?;
    assert!(run_state(&rig, blocked[0]).await?.fenced());

    let second = rig.hub.host.fenced_restart_runs().await?;
    assert_eq!(second.as_slice(), &[recoverable]);
    let before = run_state(&rig, recoverable).await?;
    reconcile_runs(&rig, Some(&second), &[recoverable]).await?;
    assert_eq!(run_state(&rig, recoverable).await?, before);

    assert_eq!(rig.hub.host.fenced_restart_runs().await?, blocked);
    let retry = rig.hub.host.fenced_restart_runs().await?;
    assert_eq!(retry.as_slice(), &[recoverable]);
    reconcile_runs(&rig, Some(&retry), &[]).await?;
    assert_eq!(run_state(&rig, recoverable).await?.status, "cancelled");
    assert!(run_state(&rig, blocked[499]).await?.fenced());
    assert_eq!(rig.hub.host.fenced_restart_runs().await?, blocked);
    assert_eq!(rig.hub.host.fenced_restart_runs().await?, blocked);
    Ok(())
}

#[tokio::test]
async fn restart_recheck_advances_after_an_ineligible_legacy_page() -> Result<()> {
    let rig = fenced_rig().await?;
    let (recoverable, _) = terminal_run(&rig, "exited", true).await?;
    let legacy_ids: Vec<_> = (1..=500).map(Uuid::from_u128).collect();
    let legacy_metadata = json!(r#"{"reconciliation_pending":false}"#);
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO agent_runs
                 (id, parent_session_id, machine_id, provider, prompt, status,
                  resume_metadata_json, updated_at)
             SELECT legacy.id, run.parent_session_id, run.machine_id, run.provider, run.prompt,
                    'running', $2, '2000-01-01'::timestamptz
             FROM agent_runs run CROSS JOIN unnest($3::uuid[]) AS legacy(id)
             WHERE run.id = $1",
            &[&recoverable, &legacy_metadata, &legacy_ids],
        )
        .await?;

    let first = rig.hub.host.fenced_restart_runs().await?;
    assert!(first.is_empty(), "the first capture scanned a second page");
    assert_eq!(run_state(&rig, recoverable).await?.status, "running");

    let next = rig.hub.host.fenced_restart_runs().await?;
    assert_eq!(next.as_slice(), &[recoverable]);
    reconcile_runs(&rig, Some(&next), &[]).await?;
    assert_eq!(run_state(&rig, recoverable).await?.status, "cancelled");
    Ok(())
}

#[tokio::test]
async fn restart_revokes_managed_hub_access_for_a_parked_run() -> Result<()> {
    let observed = observe_parked_run_revocation(false).await?;
    assert!(observed.could_login);
    assert!(
        !observed.can_login,
        "the parked run's database role can still log in"
    );
    Ok(())
}

#[tokio::test]
async fn restart_retries_failed_managed_revocation_for_an_already_parked_run() -> Result<()> {
    let observed = observe_parked_run_revocation(true).await?;
    let (parked, login_still_live) = observed.failed_attempt.context("missing first pass")?;
    assert!(observed.could_login);
    assert_eq!(parked.status, "cancelled");
    assert_eq!(parked.reason.as_deref(), Some("daemon_stop"));
    assert!(parked.fenced());
    assert!(
        login_still_live,
        "the fixture must prevent the first revoke"
    );
    assert!(
        !observed.can_login,
        "the parked run's database role can still log in"
    );
    Ok(())
}

struct ParkedRevocation {
    could_login: bool,
    can_login: bool,
    failed_attempt: Option<(RunState, bool)>,
}

async fn observe_parked_run_revocation(fail_first: bool) -> Result<ParkedRevocation> {
    let rig = fenced_rig().await?;
    let (run, _) = terminal_run(&rig, "exited", false).await?;
    let client = rig.hub.pool.get().await?;
    let role: String = client
        .query_one(
            "SELECT role_name::text FROM gobby_agent_auth.issue_principal(
                 $1, 'agent_run', (SELECT child_session_id FROM agent_runs WHERE id = $1),
                 $1, $2, statement_timestamp() + interval '10 minutes', $3
             )",
            &[&run, &LOCAL, &Uuid::new_v4().to_string()],
        )
        .await?
        .get(0);
    let can_login = async || -> Result<bool> {
        Ok(client
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_roles WHERE rolname::text = $1 AND rolcanlogin)",
                &[&role],
            )
            .await?
            .get(0))
    };
    let outcome = async {
        let before = can_login().await?;
        let mut failed_attempt = None;
        if fail_first {
            let role = gobby_core::postgres_pool::quote_identifier(&role)?;
            // The isolated database owner can create the dependency. Exercise recovery
            // through the normal runtime role, which cannot create temporary tables.
            client
                .batch_execute(&format!(
                    "RESET ROLE;
                     CREATE TEMP TABLE fixture_revoke_dependency (id integer);
                     GRANT SELECT ON pg_temp.fixture_revoke_dependency TO {role};
                     SET ROLE gobby_daemon_runtime"
                ))
                .await?;
            let _first_pass = reconcile_runs(&rig, None, &[]).await;
            let while_blocked =
                async { Ok::<_, anyhow::Error>((run_state(&rig, run).await?, can_login().await?)) }
                    .await;
            client
                .batch_execute(
                    "RESET ROLE;
                     DROP TABLE pg_temp.fixture_revoke_dependency;
                     SET ROLE gobby_daemon_runtime",
                )
                .await?;
            failed_attempt = Some(while_blocked?);
        }
        reconcile_runs(&rig, None, &[]).await?;
        Ok(ParkedRevocation {
            could_login: before,
            can_login: can_login().await?,
            failed_attempt,
        })
    }
    .await;
    // The isolated database is dropped by the fixture, but login roles are cluster-wide.
    client
        .query_one(
            "SELECT gobby_agent_auth.revoke_principal($1, NULL)",
            &[&run],
        )
        .await?;
    outcome
}

#[tokio::test]
async fn restart_skips_foreign_machine_runs_and_terminals_in_both_modes() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, terminal) = terminal_run(&rig, "exited", true).await?;
    let foreign = crate::wake_host::tests::NODE;
    let client = rig.hub.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET machine_id = $1 WHERE id = $2",
            &[&foreign, &run],
        )
        .await?;
    client
        .execute(
            "UPDATE terminals SET machine_id = $1 WHERE id = $2",
            &[&foreign, &terminal],
        )
        .await?;
    let before = run_state(&rig, run).await?;
    let terminal_row = async || -> Result<Value> {
        Ok(client
            .query_one(
                "SELECT to_jsonb(t) FROM terminals t WHERE id = $1",
                &[&terminal],
            )
            .await?
            .get(0))
    };
    let terminal_before = terminal_row().await?;
    let selected = [run];
    for run_ids in [None, Some(selected.as_slice())] {
        reconcile_runs(&rig, run_ids, &[]).await?;
        assert_eq!(run_state(&rig, run).await?, before);
        assert_eq!(terminal_row().await?, terminal_before);
    }
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn restart_keeps_a_run_fenced_if_its_terminal_was_rebound() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, terminal) = terminal_run(&rig, "exited", true).await?;
    let (replacement, _) = terminal_run(&rig, "live", false).await?;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET agent_run_id = $1 WHERE id = $2",
            &[&replacement, &terminal],
        )
        .await?;
    let before = run_state(&rig, run).await?;
    reconcile_runs(&rig, Some(&[run]), &[]).await?;
    assert_eq!(run_state(&rig, run).await?, before);
    assert!(before.fenced());
    assert_eq!(before.status, "running");
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn restart_sweep_leaves_live_seats_and_never_writes_to_the_pane() -> Result<()> {
    let rig = fenced_rig().await?;
    let active = active_seat(&rig, 410, UNSETTLED, before_restart()).await?;
    let horizon = Utc::now().timestamp_millis();
    rig.pane.fire(Interrupt::Turn(Some(true))).await;
    reconcile_sessions(&rig, horizon, &[]).await?;
    assert_eq!(session_status(&rig, active).await?, "active");

    let eligible = active_seat(&rig, 412, UNSETTLED, before_restart()).await?;
    rig.pane.fire(Interrupt::Turn(Some(false))).await;
    reconcile_sessions(&rig, horizon, &[active]).await?;
    assert_eq!(session_status(&rig, eligible).await?, "idle");
    assert_eq!(session_status(&rig, active).await?, "active");
    let effects = rig.hub.sent.take();
    assert_eq!(effects.len(), 1);
    reconcile_sessions(&rig, horizon, &[active]).await?;
    assert!(rig.hub.sent.take().is_empty());
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn restart_run_and_session_steps_refuse_revoked_or_replaced_authority() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, _) = terminal_run(&rig, "exited", false).await?;
    let before = run_state(&rig, run).await?;
    let session = active_seat(&rig, 414, UNSETTLED, before_restart()).await?;
    let horizon = Utc::now().timestamp_millis();
    let first = rig.hub.pool.capture_fence();
    rig.hub.pool.revoke_fence();
    assert!(matches!(
        first.clone().scope(reconcile_runs(&rig, None, &[])).await,
        Err(RunReadError::Transaction(TransactionError::Stale(_)))
    ));
    assert!(matches!(
        first
            .clone()
            .scope(reconcile_sessions(&rig, horizon, &[]))
            .await,
        Err(TransactionError::Stale(_))
    ));

    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    rig.hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    assert!(matches!(
        first.clone().scope(reconcile_runs(&rig, None, &[])).await,
        Err(RunReadError::Transaction(TransactionError::Stale(_)))
    ));
    assert!(matches!(
        first.scope(reconcile_sessions(&rig, horizon, &[])).await,
        Err(TransactionError::Stale(_))
    ));
    assert_eq!(run_state(&rig, run).await?, before);
    assert_eq!(session_status(&rig, session).await?, "active");
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// A barrier ID that is no UUID.
const MALFORMED: &str = "not-a-uuid";

/// A settled, safe barrier that holds back `runs` and `sessions`.
fn barrier(runs: &[String], sessions: &[String]) -> BarrierOutcome {
    BarrierOutcome {
        settled: true,
        session_recovery_safe: true,
        excluded_session_ids: sessions.to_vec(),
        queued_run_ids: runs.to_vec(),
        queued_session_ids: Vec::new(),
    }
}

/// The drain and the classification of a hook barrier that ended in this outcome.
struct Barrier(BarrierOutcome);

impl NativeRecoveryStep for Barrier {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            Ok(match input.drain {
                Some(_) => StepOutput::Outcome(self.0.clone()),
                None => StepOutput::Drain(DrainFields {
                    replayed: 0,
                    timed_out: false,
                    unresolved_run_ids: Vec::new(),
                    unresolved_session_ids: Vec::new(),
                    residue_hook_count: 0,
                    live_hook_count: 0,
                    receipt_count: 0,
                }),
            })
        })
    }
}

/// The installed restart steps beside a barrier that ends in `outcome`, over the rig's hub.
fn recovery(rig: &Rig, outcome: &BarrierOutcome) -> (FamilyContext, Vec<Registration>) {
    let registry = RecoveryRegistry::default();
    for slot in [
        RecoverySlot::HookInboxDrain,
        RecoverySlot::HookBarrierClassification,
    ] {
        registry
            .register(
                "probe_family",
                slot,
                StepTiming::EveryStart,
                Arc::new(Barrier(outcome.clone())),
            )
            .expect("each slot takes one registration");
    }
    let mut extensions = Extensions::new();
    extensions.insert(registry.clone());
    extensions.insert(NativeAttentionHost::new(
        Arc::clone(&rig.hub.pool),
        LOCAL,
        None,
        Arc::new(|_| {}),
    ));
    install_restart_reconciliation(&extensions);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&rig.hub.pool)),
        config,
        home: std::path::PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    (ctx, registry.freeze())
}

/// Runs the installed step of `slot` after a barrier that ended in `outcome`.
async fn restart_step(
    rig: &Rig,
    slot: RecoverySlot,
    outcome: &BarrierOutcome,
) -> Result<StepOutput, HookError> {
    let (ctx, steps) = recovery(rig, outcome);
    let step = steps
        .iter()
        .find(|entry| entry.slot == slot)
        .expect("the restart step is installed");
    step.step
        .run(
            &ctx,
            StepInput {
                spawn: SpawnKind::FirstStart,
                restart_horizon_ms: Utc::now().timestamp_millis(),
                drain: None,
                outcome: Some(outcome),
                barrier: Some(BarrierProvenance::Succeeded),
                barrier_complete: Some(true),
            },
        )
        .await
}

/// The periodic recheck of the fenced runs after a barrier that ended in `outcome`.
async fn reclassify(rig: &Rig, outcome: &BarrierOutcome) -> Result<u64, HookError> {
    let (ctx, steps) = recovery(rig, outcome);
    RecoveryDriver::new(
        RECOVERY_ORDER,
        steps,
        Vec::new(),
        ctx,
        RecoveryProgress::new(),
        RunMode::Standalone,
        Utc::now().timestamp_millis(),
    )
    .reclassify_native_fenced_runs()
    .await
}

/// `result` failed, and its error does not repeat the malformed ID.
fn assert_refused<T: std::fmt::Debug>(result: Result<T, HookError>) {
    let error = result.expect_err("a malformed barrier ID fails the step");
    assert!(!format!("{error:?}").contains(MALFORMED), "{error:?}");
}

/// A held-back run whose ID cannot be read must not be settled as if nothing were queued for it.
/// RED: the ID is dropped, and the run is cancelled.
#[tokio::test]
async fn restart_steps_change_nothing_after_a_malformed_barrier_id() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, _) = terminal_run(&rig, "exited", false).await?;
    let before = run_state(&rig, run).await?;
    let slot = RecoverySlot::AgentRunReconciliation;
    let malformed = [MALFORMED.to_owned()];
    assert_refused(restart_step(&rig, slot, &barrier(&malformed, &[])).await);
    assert_eq!(run_state(&rig, run).await?, before);
    assert_refused(
        restart_step(
            &rig,
            RecoverySlot::RestartSessionReconciliation,
            &barrier(&[], &malformed),
        )
        .await,
    );

    let held = barrier(&[run.to_string()], &[]);
    assert_eq!(
        restart_step(&rig, slot, &held).await,
        Ok(StepOutput::Done),
        "a readable ID holds its run back"
    );
    assert_eq!(run_state(&rig, run).await?, before);
    Ok(())
}

/// The periodic recheck reads the same IDs. RED: the ID is dropped, and the run is cancelled.
#[tokio::test]
async fn the_fenced_recheck_changes_nothing_after_a_malformed_barrier_id() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, _) = terminal_run(&rig, "exited", true).await?;
    let before = run_state(&rig, run).await?;
    assert_refused(reclassify(&rig, &barrier(&[MALFORMED.to_owned()], &[])).await);
    assert_eq!(run_state(&rig, run).await?, before);

    let held = barrier(&[run.to_string()], &[]);
    assert_eq!(reclassify(&rig, &held).await, Ok(0));
    assert_eq!(run_state(&rig, run).await?, before);
    Ok(())
}
