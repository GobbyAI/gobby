use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::restart::{park_run_in, revoke_parked_run};
use gobby_core::bootstrap::RunMode;
use gobby_core::family::lifecycle::{HookError, SpawnKind};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::{PooledClient, TransactionError};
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

    fn blocked(&self) -> Option<&str> {
        self.metadata
            .as_ref()?
            .get("reconciliation_blocked_reason")?
            .as_str()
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
                    'running', $2, run.resume_metadata_json || jsonb_build_object(
                      'reconciliation_blocked_reason', 'terminal_ownership_mismatch'),
                    '2000-01-01'::timestamptz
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
    revokes_a_parked_run("exited", true).await
}

#[tokio::test]
async fn restart_revokes_managed_hub_access_if_the_parked_run_s_terminal_has_no_owner() -> Result<()>
{
    revokes_a_parked_run("exited", false).await
}

#[tokio::test]
async fn host_death_revokes_managed_hub_access_before_the_terminal_exits() -> Result<()> {
    revokes_a_parked_run("orphaned", true).await
}

async fn revokes_a_parked_run(terminal: &str, owned: bool) -> Result<()> {
    let observed = observe_parked_run_revocation(terminal, owned, false).await?;
    assert!(observed.could_login);
    assert!(
        !observed.can_login,
        "the parked run's database role can still log in"
    );
    Ok(())
}

#[tokio::test]
async fn restart_retries_failed_managed_revocation_for_an_already_parked_run() -> Result<()> {
    retries_a_failed_revocation("exited").await
}

#[tokio::test]
async fn the_sweep_retries_a_failed_revocation_while_the_terminal_is_orphaned() -> Result<()> {
    retries_a_failed_revocation("orphaned").await
}

async fn retries_a_failed_revocation(terminal: &str) -> Result<()> {
    let observed = observe_parked_run_revocation(terminal, true, true).await?;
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

/// The daemon's own settlement of a dead host parks the run and revokes its access, while the
/// terminal is still orphaned.
#[cfg(unix)]
#[tokio::test]
async fn the_daemon_revokes_the_run_it_parks_when_its_host_dies() -> Result<()> {
    let observed = observe_parked_run_revocation("live", true, false).await?;
    assert!(observed.could_login);
    assert_eq!(observed.run.status, "cancelled");
    assert_eq!(observed.run.reason.as_deref(), Some("daemon_stop"));
    assert_eq!(observed.terminal, "orphaned");
    assert!(
        !observed.can_login,
        "the parked run's database role can still log in"
    );
    Ok(())
}

/// Lists `terminal` as the live child of its host and then loses that host. No process has the
/// recorded birth, so nothing is signalled.
#[cfg(unix)]
async fn lose_host(rig: &Rig, terminal: Uuid) -> Result<()> {
    let key = format!("wake-{terminal}");
    let process = json!({"host_terminal_id": key, "pgid": 999_999, "start_time": 123.25});
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET process = $2 WHERE id = $1",
            &[&terminal, &process],
        )
        .await?;
    let inventory = gobby_terminals::control::Inventory {
        epoch: "fixture".into(),
        seq: 1,
        terminals: vec![json!({
            "terminal_id": terminal.to_string(), "spawn_key": key, "host_terminal_id": key,
            "commit_state": "committed", "pgid": 999_999, "start_time": 123.25
        })],
    };
    crate::state_services::tests::lose_terminal_host(
        &rig.hub.pool,
        LOCAL,
        WriteFence::new(DEPLOYMENT, 1),
        rig.hub.sent.sink(),
        &inventory,
    )
    .await
}

struct ParkedRevocation {
    could_login: bool,
    can_login: bool,
    failed_attempt: Option<(RunState, bool)>,
    run: RunState,
    terminal: String,
}

/// Parks `run` as the settlement of its dead host's `terminal` does.
async fn park_run(rig: &Rig, run: Uuid, terminal: Uuid) -> Result<bool, RunReadError> {
    let sink = rig.hub.sent.sink();
    rig.hub
        .pool
        .transaction(None, async |tx| {
            park_run_in(tx, LOCAL, run, terminal, &sink).await
        })
        .await
}

#[tokio::test]
async fn host_death_parks_only_a_run_that_still_owns_its_terminal() -> Result<()> {
    let rig = fenced_rig().await?;
    let (stopping, stopping_terminal) = terminal_run(&rig, "live", false).await?;
    let (rebound, _) = terminal_run(&rig, "live", false).await?;
    let (closed, closed_terminal) = terminal_run(&rig, "live", false).await?;
    let (free, free_terminal) = terminal_run(&rig, "live", false).await?;
    let client = rig.hub.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET pending_terminal_action = 'cancel' WHERE id = $1",
            &[&stopping],
        )
        .await?;
    let task = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, closed_at, closed_reason)
             VALUES ($1, $2, 'fixture', 1, now(), 'done')",
            &[&task, &PROJECT],
        )
        .await?;
    client
        .execute(
            "UPDATE agent_runs SET task_id = $2 WHERE id = $1",
            &[&closed, &task],
        )
        .await?;

    for (what, run, terminal) in [
        ("a run that is already ending", stopping, stopping_terminal),
        ("a run bound to another terminal", rebound, free_terminal),
        ("a run of a closed task", closed, closed_terminal),
    ] {
        let before = run_state(&rig, run).await?;
        assert!(!park_run(&rig, run, terminal).await?, "parked {what}");
        assert_eq!(run_state(&rig, run).await?, before, "changed {what}");
    }

    assert!(park_run(&rig, free, free_terminal).await?);
    let parked = run_state(&rig, free).await?;
    assert_eq!(parked.status, "cancelled");
    assert_eq!(parked.reason.as_deref(), Some("daemon_stop"));
    Ok(())
}

/// An exited terminal's run is parked by the sweep, an orphaned one's by its settlement.
async fn observe_parked_run_revocation(
    state: &str,
    owned: bool,
    fail_first: bool,
) -> Result<ParkedRevocation> {
    let rig = fenced_rig().await?;
    let (run, terminal) = terminal_run(&rig, state, false).await?;
    let first_pass = async || -> Result<()> {
        #[cfg(unix)]
        if state == "live" {
            return lose_host(&rig, terminal).await;
        }
        if state != "orphaned" {
            return Ok(reconcile_runs(&rig, None, &[]).await?);
        }
        park_run(&rig, run, terminal).await?;
        Ok(revoke_parked_run(&rig.hub.pool, LOCAL, run).await?)
    };
    let client = rig.hub.pool.get().await?;
    let role = issue_login(&client, run).await?;
    let can_login = async || can_login(&client, &role).await;
    let outcome = async {
        let before = can_login().await?;
        if !owned {
            disown(&rig, terminal).await?;
        }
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
            let _first_pass = first_pass().await;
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
            reconcile_runs(&rig, None, &[]).await?;
        } else {
            first_pass().await?;
        }
        // The daemon revokes beside the settlement, which waits for no database role.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state == "live" && can_login().await? && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(ParkedRevocation {
            could_login: before,
            can_login: can_login().await?,
            failed_attempt,
            run: run_state(&rig, run).await?,
            terminal: client
                .query_one("SELECT state FROM terminals WHERE id = $1", &[&terminal])
                .await?
                .try_get(0)?,
        })
    }
    .await;
    drop_login(&client, run).await?;
    outcome
}

/// Issues `run` a managed database role and returns its name.
async fn issue_login(client: &PooledClient, run: Uuid) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT role_name::text FROM gobby_agent_auth.issue_principal(
                 $1, 'agent_run', (SELECT child_session_id FROM agent_runs WHERE id = $1),
                 $1, $2, statement_timestamp() + interval '10 minutes', $3
             )",
            &[&run, &LOCAL, &Uuid::new_v4().to_string()],
        )
        .await?
        .try_get(0)?)
}

async fn can_login(client: &PooledClient, role: &str) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS (SELECT FROM pg_roles WHERE rolname::text = $1 AND rolcanlogin)",
            &[&role],
        )
        .await?
        .try_get(0)?)
}

/// The isolated database is dropped by the fixture, but login roles are cluster-wide.
async fn drop_login(client: &PooledClient, run: Uuid) -> Result<()> {
    client
        .query_one(
            "SELECT gobby_agent_auth.revoke_principal($1, NULL)",
            &[&run],
        )
        .await?;
    Ok(())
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
    reconcile_runs(&rig, Some(&[run]), &[]).await?;
    let kept = run_state(&rig, run).await?;
    assert!(kept.fenced());
    assert_eq!(kept.status, "running");
    assert_eq!(kept.blocked(), Some("terminal_ownership_mismatch"));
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

/// Leaves `terminal` with no owning run.
async fn disown(rig: &Rig, terminal: Uuid) -> Result<()> {
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET agent_run_id = NULL WHERE id = $1",
            &[&terminal],
        )
        .await?;
    Ok(())
}

/// Python refuses only a terminal that another run owns. The session check stays.
#[tokio::test]
async fn a_terminal_without_an_owner_is_evidence_for_the_run_that_names_it() -> Result<()> {
    let rig = fenced_rig().await?;
    let (live, live_terminal) = terminal_run(&rig, "live", true).await?;
    let (exited, exited_terminal) = terminal_run(&rig, "exited", true).await?;
    let (other, other_terminal) = terminal_run(&rig, "exited", true).await?;
    for terminal in [live_terminal, exited_terminal, other_terminal] {
        disown(&rig, terminal).await?;
    }
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE agent_runs SET child_session_id = parent_session_id WHERE id = $1",
            &[&other],
        )
        .await?;
    reconcile_runs(&rig, Some(&[live, exited, other]), &[]).await?;

    let other = run_state(&rig, other).await?;
    assert_eq!(other.status, "running");
    assert!(other.fenced());
    let live = run_state(&rig, live).await?;
    assert_eq!(live.status, "running");
    assert!(!live.fenced(), "the live run stayed fenced");
    let parked = run_state(&rig, exited).await?;
    assert_eq!(
        (parked.status.as_str(), parked.reason.as_deref()),
        ("cancelled", Some("daemon_stop"))
    );
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// Python's `_fence_reconciliation_run` writes only when the reason changes.
#[tokio::test]
async fn a_fence_shows_its_latest_reason_and_a_repeat_writes_nothing() -> Result<()> {
    let rig = fenced_rig().await?;
    let (run, terminal) = terminal_run(&rig, "pending", false).await?;
    reconcile_runs(&rig, None, &[]).await?;
    let pending = run_state(&rig, run).await?;
    assert!(pending.fenced());
    assert_eq!(pending.blocked(), Some("native_terminal_pending"));

    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state = 'orphaned', host_epoch = 'fixture',
                 locator = jsonb_build_object('host_terminal_id', spawn_key),
                 locator_key = 'native:fixture:' || spawn_key
             WHERE id = $1",
            &[&terminal],
        )
        .await?;
    reconcile_runs(&rig, Some(&[run]), &[]).await?;
    let orphaned = run_state(&rig, run).await?;
    assert!(orphaned.fenced());
    assert_eq!(orphaned.blocked(), Some("native_terminal_orphaned"));
    reconcile_runs(&rig, Some(&[run]), &[]).await?;
    assert_eq!(run_state(&rig, run).await?, orphaned);
    Ok(())
}

/// Gives `run` a task, and that task the lease of `holder` with its action kind.
async fn lease(rig: &Rig, run: Uuid, seq: i32, holder: Option<(Uuid, &str)>) -> Result<Uuid> {
    let task = Uuid::new_v4();
    let client = rig.hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'fixture', $3)",
            &[&task, &PROJECT, &seq],
        )
        .await?;
    client
        .execute(
            "UPDATE agent_runs SET task_id = $2 WHERE id = $1",
            &[&run, &task],
        )
        .await?;
    if let Some((holder, kind)) = holder {
        client
            .execute(
                "INSERT INTO task_dispatch_mutex
                   (task_id, lease_until, lease_holder, run_id, action_kind)
                 VALUES ($1, now() - interval '1 hour', 'fixture-holder', $2, $3)",
                &[&task, &holder, &kind],
            )
            .await?;
    }
    Ok(task)
}

/// The run, holder and kind of the task's lease, and whether it runs for about ten minutes.
async fn stored_lease(rig: &Rig, task: Uuid) -> Result<Value> {
    Ok(rig
        .hub
        .pool
        .get()
        .await?
        .query_opt(
            "SELECT jsonb_build_array(run_id, lease_holder, action_kind,
               lease_until BETWEEN now() + interval '9 minutes' AND now() + interval '11 minutes')
             FROM task_dispatch_mutex WHERE task_id = $1",
            &[&task],
        )
        .await?
        .map_or(Value::Null, |row| row.get(0)))
}

/// Python's `renew_owned_for_run`, and the fence each outcome clears or keeps.
#[tokio::test]
async fn a_surviving_run_keeps_only_a_dispatch_lease_of_its_own() -> Result<()> {
    let rig = fenced_rig().await?;
    let rival = Uuid::new_v4();
    for (seq, (case, kind, own, restores)) in (1..).zip([
        ("own", Some("spawn_agent"), true, false),
        ("foreign", Some("spawn_agent"), false, true),
        ("heartbeat", Some("heartbeat"), true, true),
        ("missing, taken by its own spawn", None, true, true),
        ("missing, never taken", None, true, false),
    ]) {
        let (run, _) = terminal_run(&rig, "live", true).await?;
        let holder = if own { run } else { rival };
        let task = lease(&rig, run, seq, kind.map(|kind| (holder, kind))).await?;
        if restores {
            rig.hub
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                       || jsonb_build_object('spawn_lease_run_id', id::text) WHERE id = $1",
                    &[&run],
                )
                .await?;
        }
        reconcile_runs(&rig, Some(&[run]), &[]).await?;
        let expected = match case {
            "own" => json!([run, "fixture-holder", "spawn_agent", true]),
            "foreign" => json!([rival, "fixture-holder", "spawn_agent", false]),
            "missing, taken by its own spawn" => {
                json!([
                    run,
                    format!("spawn-agent:restore:{run}"),
                    "spawn_agent",
                    true
                ])
            }
            _ => Value::Null,
        };
        assert_eq!(stored_lease(&rig, task).await?, expected, "{case}");
        let state = run_state(&rig, run).await?;
        assert_eq!(state.status, "running", "{case}");
        assert_eq!(state.fenced(), !own, "{case}");
    }
    Ok(())
}

/// Python writes nothing for a live run whose task another run has leased.
#[tokio::test]
async fn a_foreign_dispatch_lease_leaves_the_run_as_it_is() -> Result<()> {
    let rig = fenced_rig().await?;
    let rival = Uuid::new_v4();
    for (seq, fenced) in [(1, true), (2, false)] {
        let (run, _) = terminal_run(&rig, "live", fenced).await?;
        let task = lease(&rig, run, seq, Some((rival, "spawn_agent"))).await?;
        let before = run_state(&rig, run).await?;
        // Only a startup pass considers a run without a fence.
        let selected = [run];
        reconcile_runs(&rig, fenced.then_some(&selected[..]), &[]).await?;
        assert_eq!(run_state(&rig, run).await?, before, "fenced: {fenced}");
        assert_eq!(
            stored_lease(&rig, task).await?,
            json!([rival, "fixture-holder", "spawn_agent", false])
        );
    }
    Ok(())
}

/// Python does not check this. A terminal without an owner proves nothing for one run
/// while another live run names it too.
#[tokio::test]
async fn a_terminal_without_an_owner_that_two_live_runs_name_restores_neither() -> Result<()> {
    let rig = fenced_rig().await?;
    for (seq, status) in [(1, "pending"), (2, "running")] {
        let (run, terminal) = terminal_run(&rig, "live", true).await?;
        disown(&rig, terminal).await?;
        let task = lease(&rig, run, seq, Some((run, "spawn_agent"))).await?;
        let (rival, _) = terminal_run(&rig, "live", true).await?;
        rig.hub
            .pool
            .get()
            .await?
            .execute(
                "UPDATE agent_runs SET terminal_id = $2, status = $3, child_session_id =
                   (SELECT session_id FROM terminals WHERE id = $2) WHERE id = $1",
                &[&rival, &terminal, &status],
            )
            .await?;
        reconcile_runs(&rig, Some(&[run, rival]), &[]).await?;
        for run in [run, rival] {
            assert!(run_state(&rig, run).await?.fenced(), "rival {status}");
        }
        assert_eq!(
            stored_lease(&rig, task).await?,
            json!([run, "fixture-holder", "spawn_agent", false]),
            "rival {status}"
        );

        rig.hub
            .pool
            .get()
            .await?
            .execute(
                "UPDATE agent_runs SET status = 'completed', completed_at = now() WHERE id = $1",
                &[&rival],
            )
            .await?;
        reconcile_runs(&rig, Some(&[run]), &[]).await?;
        assert!(
            !run_state(&rig, run).await?.fenced(),
            "a finished rival still counts"
        );
    }
    Ok(())
}

/// Lets `rival` name `terminal` in `status`, without owning it.
async fn name_terminal(
    client: &PooledClient,
    rival: Uuid,
    terminal: Uuid,
    status: &str,
) -> Result<()> {
    client
        .execute(
            "UPDATE agent_runs SET terminal_id = $2, status = $3 WHERE id = $1",
            &[&rival, &terminal, &status],
        )
        .await?;
    Ok(())
}

async fn finish(client: &PooledClient, run: Uuid) -> Result<()> {
    client
        .execute(
            "UPDATE agent_runs SET status = 'success', completed_at = now() WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok(())
}

/// A parked run with a login that is still live, on an exited terminal without an owner.
async fn parked_without_owner(rig: &Rig) -> Result<(Uuid, Uuid, String)> {
    let (run, terminal) = terminal_run(rig, "exited", true).await?;
    disown(rig, terminal).await?;
    let client = rig.hub.pool.get().await?;
    let role = issue_login(&client, run).await?;
    client
        .execute(
            "UPDATE agent_runs SET status = 'cancelled', terminal_reason = 'daemon_stop',
                 completed_at = now() WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok((run, terminal, role))
}

#[tokio::test]
async fn an_exited_terminal_without_an_owner_parks_no_run_while_another_names_it() -> Result<()> {
    let rig = fenced_rig().await?;
    for status in ["queued", "pending", "running"] {
        let (run, terminal) = terminal_run(&rig, "exited", false).await?;
        disown(&rig, terminal).await?;
        let (rival, _) = terminal_run(&rig, "live", false).await?;
        let client = rig.hub.pool.get().await?;
        name_terminal(&client, rival, terminal, status).await?;
        reconcile_runs(&rig, None, &[rival]).await?;
        let kept = run_state(&rig, run).await?;
        assert_eq!(kept.status, "running", "rival {status}");
        assert!(kept.fenced(), "rival {status}");
        assert_eq!(
            kept.blocked(),
            Some("terminal_ownership_mismatch"),
            "rival {status}"
        );

        finish(&client, rival).await?;
        reconcile_runs(&rig, Some(&[run]), &[]).await?;
        assert_eq!(
            run_state(&rig, run).await?.status,
            "cancelled",
            "rival {status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_parked_run_keeps_its_credential_while_another_run_names_its_ownerless_terminal()
-> Result<()> {
    let rig = fenced_rig().await?;
    for status in ["queued", "pending", "running"] {
        let (rival, _) = terminal_run(&rig, "live", false).await?;
        let (run, terminal, role) = parked_without_owner(&rig).await?;
        let client = rig.hub.pool.get().await?;
        let observed = async {
            name_terminal(&client, rival, terminal, status).await?;
            revoke_parked_run(&rig.hub.pool, LOCAL, run).await?;
            let shared = can_login(&client, &role).await?;
            finish(&client, rival).await?;
            revoke_parked_run(&rig.hub.pool, LOCAL, run).await?;
            Ok::<_, anyhow::Error>((shared, can_login(&client, &role).await?))
        }
        .await;
        drop_login(&client, run).await?;
        assert_eq!(observed?, (true, false), "rival {status}");
    }
    Ok(())
}

/// The reference is written before the revocation starts and committed while it runs.
#[tokio::test]
async fn a_revocation_waits_for_an_uncommitted_reference_to_its_ownerless_terminal() -> Result<()> {
    let rig = fenced_rig().await?;
    let (rival, _) = terminal_run(&rig, "live", false).await?;
    let (run, terminal, role) = parked_without_owner(&rig).await?;
    let client = rig.hub.pool.get().await?;
    let observed = async {
        client.batch_execute("BEGIN").await?;
        name_terminal(&client, rival, terminal, "running").await?;
        let commit_once_blocked = async {
            let blocked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let waiting: bool = client
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await?
                        .try_get(0)?;
                    if waiting {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await;
            client.batch_execute("COMMIT").await?;
            match blocked {
                Ok(polled) => polled.map(|()| true),
                Err(_elapsed) => Ok(false),
            }
        };
        let (revoked, waited) = tokio::join!(
            revoke_parked_run(&rig.hub.pool, LOCAL, run),
            commit_once_blocked
        );
        revoked?;
        Ok::<_, anyhow::Error>((waited?, can_login(&client, &role).await?))
    }
    .await;
    drop_login(&client, run).await?;
    let (waited, kept) = observed?;
    assert!(waited, "the revocation did not wait for the reference");
    assert!(
        kept,
        "the login was revoked although another live run names the terminal"
    );
    Ok(())
}

/// A relaunch takes the lease again only if the parked run held one of its own spawn.
#[tokio::test]
async fn parking_releases_the_run_s_dispatch_lease_and_records_it() -> Result<()> {
    let rig = fenced_rig().await?;
    let rival = Uuid::new_v4();
    for (seq, (case, kind, own, held)) in (1..).zip([
        ("own", Some("spawn_agent"), true, true),
        ("foreign", Some("spawn_agent"), false, false),
        ("heartbeat", Some("heartbeat"), true, false),
        ("missing", None, true, false),
    ]) {
        let (run, _) = terminal_run(&rig, "exited", false).await?;
        let holder = if own { run } else { rival };
        let task = lease(&rig, run, seq, kind.map(|kind| (holder, kind))).await?;
        reconcile_runs(&rig, Some(&[run]), &[]).await?;
        let expected = if own {
            Value::Null
        } else {
            json!([rival, "fixture-holder", "spawn_agent", false])
        };
        assert_eq!(stored_lease(&rig, task).await?, expected, "{case}");
        let state = run_state(&rig, run).await?;
        assert_eq!(state.status, "cancelled", "{case}");
        assert_eq!(
            state.metadata.context("the parked run has no metadata")?["daemon_stop_dispatch_lease_held"],
            held,
            "{case}"
        );
    }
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
