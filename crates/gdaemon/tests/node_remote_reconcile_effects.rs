use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::session_end_decision::{IncompleteStep, ResultSources, SessionEndFacts};
use gobby_agents::termination::EndedRunOutcome;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::hook_session_end::{SessionEndRelease, SessionEndReleases};
use gobby_daemon::node_commands::{
    EmptyResult, ExitReason, ReplyResult, ReportAgent, ReportExit, StopExactResult, StopExactStatus,
};
use gobby_daemon::nodes::remote_reconcile::{
    DeadTerminalReason, ExitSettlement, ExitTransition, SWEEP_CLEANUP_REASON,
};
use gobby_daemon::nodes::remote_reconcile_effects::{
    AbsentSettled, AbsentTerminal, CleanExit, CleanExitAdmission, CleanExitFacts, DeadReasonInputs,
    SpawnIdentity, SpawnIdentityError, admit_clean_exit, apply_absent_started, apply_clean_exit,
    apply_fence_stopped, apply_spawn_identity, apply_sweep_cleanup, apply_unlaunched_exit,
    settle_clean_exit,
};
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::RunDatabase;
use gobby_workflows::event::TurnDisposition;
use uuid::{Uuid, uuid};

use super::fixture_database::ready_database;

#[path = "node_remote_reconcile_effects/job.rs"]
mod job;

const HUB: Uuid = uuid!("26769000-0000-4000-8000-000000000001");
const NODE: Uuid = uuid!("26769000-0000-4000-8000-000000000002");
const OWNER: Uuid = uuid!("26769000-0000-4000-8000-000000000003");
const PROJECT: Uuid = uuid!("26769000-0000-4000-8000-000000000004");
const PARENT: Uuid = uuid!("26769000-0000-4000-8000-000000000005");
const CHILD: Uuid = uuid!("26769000-0000-4000-8000-000000000006");
const RUN: Uuid = uuid!("26769000-0000-4000-8000-000000000007");
const TERM: Uuid = uuid!("26769000-0000-4000-8000-000000000008");
const OTHER_CHILD: Uuid = uuid!("26769000-0000-4000-8000-000000000009");
const OTHER_RUN: Uuid = uuid!("26769000-0000-4000-8000-00000000000a");
const UNKNOWN: Uuid = uuid!("26769000-0000-4000-8000-00000000000b");
const OTHER_TERM: Uuid = uuid!("26769000-0000-4000-8000-00000000000c");
const DEPLOYMENT: &str = "node-remote-reconcile-effects-fixture";
const LOCATOR_KEY: &str = "native:reconcile-effects-host:fixture-slot";
const SPAWN_KEY: &str = "native:reconcile-effects-host:spawn-slot";
const SPAWN_LOCATOR: &str = r#"{"host_terminal_id": "spawn-slot"}"#;
const HOST_EPOCH: u64 = 7;
const PID: i32 = 4242;

/// One run of `NODE` with child session `CHILD` and terminal `TERM`, plus an active
/// sibling run `OTHER_RUN` that no effect may touch.
struct Fixture {
    pool: Arc<Pool>,
    database: RunDatabase,
}

impl Fixture {
    async fn new(run_status: &str, metadata: &str, terminal_state: &str) -> Result<Option<Self>> {
        let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-node-remote-reconcile-effects".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(DEPLOYMENT, 1));
        // A pending terminal has no identity yet.
        let identity = if terminal_state == "pending" {
            "NULL, NULL, NULL".to_owned()
        } else {
            format!(
                "'{{\"host_terminal_id\":\"fixture-slot\"}}'::jsonb, '{LOCATOR_KEY}', \
                 'reconcile-effects-host'"
            )
        };
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                VALUES ('{DEPLOYMENT}', 1, 'fixture');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{OWNER}', 'reconcile-effects@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{HUB}', 'reconcile-effects-hub', '{OWNER}'),
                ('{NODE}', 'reconcile-effects-node', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'reconcile-effects-project');
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                ('{PARENT}', 'reconcile-parent', '{NODE}', 'codex', '{PROJECT}', 1, 'active'),
                ('{CHILD}', '{CHILD}', '{NODE}', 'codex', '{PROJECT}', 2, 'active'),
                ('{OTHER_CHILD}', '{OTHER_CHILD}', '{NODE}', 'codex', '{PROJECT}', 3, 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, resume_metadata_json) VALUES
                ('{RUN}', '{NODE}', '{PARENT}', '{CHILD}', 'codex', 'fixture', '{run_status}',
                 '{metadata}'::jsonb),
                ('{OTHER_RUN}', '{NODE}', '{PARENT}', '{OTHER_CHILD}', 'codex', 'fixture',
                 'running', '{{}}'::jsonb);
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';
             UPDATE sessions SET agent_run_id = '{OTHER_RUN}' WHERE id = '{OTHER_CHILD}';
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{TERM}', 'native', 'gobby', '{terminal_state}', 'reconcile-effects-terminal',
                 '{NODE}', '{PROJECT}', '{CHILD}', '{RUN}', {identity});
             UPDATE agent_runs SET terminal_id = '{TERM}' WHERE id = '{RUN}';"
        ))
            .await?;
        drop(client);
        Ok(Some(Self {
            pool: Arc::new(pool),
            database,
        }))
    }

    async fn rows(&self) -> Result<Rows> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT ar.status, ar.error, ar.completed_at IS NOT NULL, s.status, t.state,
                        t.locator_key, other.status, other_session.status
                 FROM agent_runs ar
                 JOIN sessions s ON s.id = ar.child_session_id
                 JOIN terminals t ON t.id = $2
                 JOIN agent_runs other ON other.id = $3
                 JOIN sessions other_session ON other_session.id = other.child_session_id
                 WHERE ar.id = $1",
                &[&RUN, &TERM, &OTHER_RUN],
            )
            .await?;
        Ok(Rows {
            run_status: row.get(0),
            run_error: row.get(1),
            run_completed: row.get(2),
            session_status: row.get(3),
            terminal_state: row.get(4),
            locator_key: row.get(5),
            other_run_status: row.get(6),
            other_session_status: row.get(7),
        })
    }

    /// Leave the run with no runtime recorded, as a run is before its spawn identity.
    async fn clear_runtime(&self) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE agent_runs SET pid = NULL, terminal_id = NULL WHERE id = $1",
                &[&RUN],
            )
            .await?;
        Ok(())
    }

    /// Move `RUN` to a second, pending terminal, as a respawn does, while `TERM` still names
    /// the run.
    async fn move_run_to_other_terminal(&self) -> Result<()> {
        self.setup(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, agent_run_id)
             VALUES ('{OTHER_TERM}', 'native', 'gobby', 'pending', 'reconcile-effects-respawn',
                 '{NODE}', '{PROJECT}', '{CHILD}', '{RUN}');
             UPDATE agent_runs SET terminal_id = '{OTHER_TERM}' WHERE id = '{RUN}';"
        ))
        .await
    }

    /// `OTHER_TERM`'s state and the run it names.
    async fn other_terminal(&self) -> Result<(String, Option<Uuid>)> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT state, agent_run_id FROM terminals WHERE id = $1",
                &[&OTHER_TERM],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }

    /// Apply fixture setup statements.
    async fn setup(&self, statements: &str) -> Result<()> {
        self.pool.get().await?.batch_execute(statements).await?;
        Ok(())
    }

    /// Record `CHILD`'s turn lifecycle as the attention row stores it.
    async fn lifecycle(&self, turn_lifecycle: &str) -> Result<()> {
        self.setup(&format!(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
             VALUES ('session:{CHILD}', '{CHILD}', 'fixture',
                     jsonb_build_object('turn_lifecycle', '{turn_lifecycle}'::jsonb))"
        ))
        .await
    }

    async fn attempt_generation(&self) -> Result<i32> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT attempt_generation FROM terminals WHERE id = $1",
                &[&TERM],
            )
            .await?
            .get(0))
    }

    async fn spawn_rows(&self) -> Result<SpawnRows> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT ar.status, ar.pid, ar.terminal_id, t.state, t.locator::text,
                        t.locator_key, t.host_epoch, other.pid, other.terminal_id
                 FROM agent_runs ar
                 JOIN terminals t ON t.id = $2
                 JOIN agent_runs other ON other.id = $3
                 WHERE ar.id = $1",
                &[&RUN, &TERM, &OTHER_RUN],
            )
            .await?;
        Ok(SpawnRows {
            run_status: row.get(0),
            pid: row.get(1),
            run_terminal: row.get(2),
            terminal_state: row.get(3),
            locator: row.get(4),
            locator_key: row.get(5),
            host_epoch: row.get(6),
            other_pid: row.get(7),
            other_terminal: row.get(8),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnRows {
    run_status: String,
    pid: Option<i32>,
    run_terminal: Option<Uuid>,
    terminal_state: String,
    locator: Option<String>,
    locator_key: Option<String>,
    host_epoch: Option<String>,
    other_pid: Option<i32>,
    other_terminal: Option<Uuid>,
}

fn agent(run_id: &str, terminal_id: &str, pid: u64) -> ReportAgent {
    ReportAgent {
        run_id: run_id.into(),
        terminal_id: terminal_id.into(),
        pid,
        locator: "spawn-slot".into(),
        locator_key: SPAWN_KEY.into(),
        workspace: None,
        pane: None,
        sandbox: None,
    }
}

fn reported() -> ReportAgent {
    agent(
        &RUN.to_string(),
        &TERM.to_string(),
        u64::from(PID.unsigned_abs()),
    )
}

/// A spawn fixture: the run in `run_status`, its terminal in `terminal_state`, no runtime yet.
async fn spawn_fixture(
    run_status: &str,
    metadata: &str,
    terminal_state: &str,
) -> Result<Option<Fixture>> {
    let Some(fixture) = Fixture::new(run_status, metadata, terminal_state).await? else {
        return Ok(None);
    };
    fixture.clear_runtime().await?;
    Ok(Some(fixture))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rows {
    run_status: String,
    run_error: Option<String>,
    run_completed: bool,
    session_status: String,
    terminal_state: String,
    locator_key: Option<String>,
    other_run_status: String,
    other_session_status: String,
}

fn sink() -> StatusSink {
    Arc::new(|_| {})
}

fn exit(run_id: Uuid, terminal_id: Uuid, launched: bool) -> ReportExit {
    ReportExit {
        run_id: run_id.to_string(),
        terminal_id: terminal_id.to_string(),
        launched,
        exit_code: None,
        reason: ExitReason::LaunchFailed,
        workspace: None,
        sandbox: None,
    }
}

fn spawn_failure() -> String {
    format!("remote spawn failed on {NODE}: launch_failed")
}

fn assert_untouched_sibling(rows: &Rows) {
    assert_eq!(rows.other_run_status, "running");
    assert_eq!(rows.other_session_status, "active");
}

#[tokio::test]
async fn unlaunched_exit_fails_pending_terminal_and_ends_active_run() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "pending").await? else {
        return Ok(());
    };
    let applied =
        apply_unlaunched_exit(&fixture.pool, sink(), NODE, &exit(RUN, TERM, false)).await?;
    assert_eq!(
        applied,
        Some(ExitSettlement {
            transition: ExitTransition::FailPending,
            cleanup_run: true,
        })
    );
    let rows = fixture.rows().await?;
    assert_eq!(rows.terminal_state, "exited");
    assert_eq!(rows.run_status, "error");
    assert_eq!(rows.run_error, Some(spawn_failure()));
    assert!(rows.run_completed);
    assert_eq!(rows.session_status, "expired");
    assert_untouched_sibling(&rows);
    Ok(())
}

#[tokio::test]
async fn unlaunched_exit_marks_started_terminal_exited_keeping_its_locator() -> Result<()> {
    for terminal_state in ["live", "orphaned"] {
        let Some(fixture) = Fixture::new("pending", "{}", terminal_state).await? else {
            return Ok(());
        };
        let applied =
            apply_unlaunched_exit(&fixture.pool, sink(), NODE, &exit(RUN, TERM, false)).await?;
        assert_eq!(
            applied,
            Some(ExitSettlement {
                transition: ExitTransition::MarkExited,
                cleanup_run: true,
            }),
            "{terminal_state}"
        );
        let rows = fixture.rows().await?;
        assert_eq!(rows.terminal_state, "exited", "{terminal_state}");
        assert_eq!(
            rows.locator_key.as_deref(),
            Some(LOCATOR_KEY),
            "{terminal_state}"
        );
        assert_eq!(rows.run_status, "error", "{terminal_state}");
        assert_eq!(rows.run_error, Some(spawn_failure()), "{terminal_state}");
        assert_untouched_sibling(&rows);
    }
    Ok(())
}

#[tokio::test]
async fn unlaunched_exit_settles_terminal_but_keeps_an_inactive_run() -> Result<()> {
    for run_status in ["success", "error", "cancelled", "queued"] {
        let Some(fixture) = Fixture::new(run_status, "{}", "live").await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        let applied =
            apply_unlaunched_exit(&fixture.pool, sink(), NODE, &exit(RUN, TERM, false)).await?;
        assert_eq!(
            applied,
            Some(ExitSettlement {
                transition: ExitTransition::MarkExited,
                cleanup_run: false,
            }),
            "{run_status}"
        );
        let rows = fixture.rows().await?;
        assert_eq!(rows.terminal_state, "exited", "{run_status}");
        assert_eq!(
            Rows {
                terminal_state: before.terminal_state.clone(),
                ..rows
            },
            before,
            "{run_status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn refused_unlaunched_exits_change_nothing() -> Result<()> {
    let mut malformed = exit(RUN, TERM, false);
    malformed.run_id = "not-a-run".into();
    let cases = [
        ("launched", "{}", "pending", NODE, exit(RUN, TERM, true)),
        (
            "foreign machine",
            "{}",
            "pending",
            HUB,
            exit(RUN, TERM, false),
        ),
        (
            "other run",
            "{}",
            "pending",
            NODE,
            exit(OTHER_RUN, TERM, false),
        ),
        (
            "unknown terminal",
            "{}",
            "pending",
            NODE,
            exit(RUN, UNKNOWN, false),
        ),
        ("malformed run", "{}", "pending", NODE, malformed),
        (
            "already exited",
            "{}",
            "exited",
            NODE,
            exit(RUN, TERM, false),
        ),
        (
            "reconciliation pending",
            r#"{"reconciliation_pending": true}"#,
            "live",
            NODE,
            exit(RUN, TERM, false),
        ),
        (
            "provisional resume",
            r#"{"daemon_stop_resume_phase": "launch_requested"}"#,
            "pending",
            NODE,
            exit(RUN, TERM, false),
        ),
        (
            "encoded reconciliation pending",
            r#""{\"reconciliation_pending\": true}""#,
            "live",
            NODE,
            exit(RUN, TERM, false),
        ),
        (
            "encoded provisional resume",
            r#""{\"daemon_stop_resume_phase\": \"prepared\"}""#,
            "pending",
            NODE,
            exit(RUN, TERM, false),
        ),
    ];
    for (case, metadata, terminal_state, machine, report) in cases {
        let Some(fixture) = Fixture::new("running", metadata, terminal_state).await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        let applied = apply_unlaunched_exit(&fixture.pool, sink(), machine, &report).await?;
        assert_eq!(applied, None, "{case}");
        assert_eq!(fixture.rows().await?, before, "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn sweep_cleanup_ends_a_still_active_run_once() -> Result<()> {
    for run_status in ["pending", "running"] {
        let Some(fixture) = Fixture::new(run_status, "{}", "exited").await? else {
            return Ok(());
        };
        assert!(
            apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?,
            "{run_status}"
        );
        let rows = fixture.rows().await?;
        assert_eq!(rows.run_status, "error", "{run_status}");
        assert_eq!(
            rows.run_error.as_deref(),
            Some(SWEEP_CLEANUP_REASON),
            "{run_status}"
        );
        assert!(rows.run_completed, "{run_status}");
        assert_eq!(rows.session_status, "expired", "{run_status}");
        assert_eq!(rows.terminal_state, "exited", "{run_status}");
        assert_untouched_sibling(&rows);
        assert!(
            !apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?,
            "{run_status}"
        );
        assert_eq!(fixture.rows().await?, rows, "{run_status}");
    }
    Ok(())
}

#[tokio::test]
async fn sweep_cleanup_leaves_inactive_missing_and_foreign_runs() -> Result<()> {
    let cases = [
        ("success", NODE, RUN),
        ("cancelled", NODE, RUN),
        ("queued", NODE, RUN),
        ("running", NODE, UNKNOWN),
        ("running", HUB, RUN),
    ];
    for (run_status, machine, run) in cases {
        let Some(fixture) = Fixture::new(run_status, "{}", "exited").await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        assert!(
            !apply_sweep_cleanup(&fixture.pool, sink(), machine, run).await?,
            "{run_status} {machine} {run}"
        );
        assert_eq!(
            fixture.rows().await?,
            before,
            "{run_status} {machine} {run}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn spawn_identity_promotes_pending_terminal_and_records_runtime() -> Result<()> {
    for run_status in ["queued", "pending", "running"] {
        let Some(fixture) = spawn_fixture(run_status, "{}", "pending").await? else {
            return Ok(());
        };
        let applied = apply_spawn_identity(&fixture.pool, NODE, &reported(), HOST_EPOCH).await?;
        assert_eq!(
            applied,
            Some(SpawnIdentity::RecordedRuntime),
            "{run_status}"
        );
        assert_eq!(
            fixture.spawn_rows().await?,
            SpawnRows {
                run_status: run_status.into(),
                pid: Some(PID),
                run_terminal: Some(TERM),
                terminal_state: "live".into(),
                locator: Some(SPAWN_LOCATOR.into()),
                locator_key: Some(SPAWN_KEY.into()),
                host_epoch: Some(HOST_EPOCH.to_string()),
                other_pid: None,
                other_terminal: None,
            },
            "{run_status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn spawn_identity_marks_terminal_exited_for_a_finished_run() -> Result<()> {
    let fixture_identity = (
        Some(r#"{"host_terminal_id": "fixture-slot"}"#.to_owned()),
        Some(LOCATOR_KEY.to_owned()),
        Some("reconcile-effects-host".to_owned()),
    );
    let spawn_identity = (
        Some(SPAWN_LOCATOR.to_owned()),
        Some(SPAWN_KEY.to_owned()),
        Some(HOST_EPOCH.to_string()),
    );
    let cases = [
        ("success", "pending", spawn_identity.clone()),
        ("error", "pending", spawn_identity.clone()),
        ("timeout", "pending", spawn_identity.clone()),
        ("cancelled", "pending", spawn_identity),
        ("success", "live", fixture_identity),
    ];
    for (run_status, terminal_state, (locator, locator_key, host_epoch)) in cases {
        let Some(fixture) = spawn_fixture(run_status, "{}", terminal_state).await? else {
            return Ok(());
        };
        let applied = apply_spawn_identity(&fixture.pool, NODE, &reported(), HOST_EPOCH).await?;
        assert_eq!(
            applied,
            Some(SpawnIdentity::MarkedExited),
            "{run_status} {terminal_state}"
        );
        assert_eq!(
            fixture.spawn_rows().await?,
            SpawnRows {
                run_status: run_status.into(),
                pid: None,
                run_terminal: None,
                terminal_state: "exited".into(),
                locator,
                locator_key,
                host_epoch,
                other_pid: None,
                other_terminal: None,
            },
            "{run_status} {terminal_state}"
        );
    }
    Ok(())
}

/// Ruling 97124cde: an unfinished run records its runtime whatever the promotion returned,
/// as `_record_spawn_identity` ignores the result of `promote_to_live`.
#[tokio::test]
async fn spawn_identity_records_runtime_when_the_terminal_is_no_longer_pending() -> Result<()> {
    for terminal_state in ["live", "orphaned", "exited"] {
        let Some(fixture) = spawn_fixture("running", "{}", terminal_state).await? else {
            return Ok(());
        };
        let before = fixture.spawn_rows().await?;
        let applied = apply_spawn_identity(&fixture.pool, NODE, &reported(), HOST_EPOCH).await?;
        assert_eq!(
            applied,
            Some(SpawnIdentity::RecordedRuntime),
            "{terminal_state}"
        );
        assert_eq!(
            fixture.spawn_rows().await?,
            SpawnRows {
                pid: Some(PID),
                run_terminal: Some(TERM),
                ..before
            },
            "{terminal_state}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn refused_spawn_identities_change_nothing() -> Result<()> {
    let (run, term) = (RUN.to_string(), TERM.to_string());
    let pid = u64::from(PID.unsigned_abs());
    let cases = [
        ("foreign machine", "{}", HUB, reported()),
        (
            "other run",
            "{}",
            NODE,
            agent(&OTHER_RUN.to_string(), &term, pid),
        ),
        (
            "unknown terminal",
            "{}",
            NODE,
            agent(&run, &UNKNOWN.to_string(), pid),
        ),
        ("malformed run", "{}", NODE, agent("not-a-run", &term, pid)),
        (
            "malformed terminal",
            "{}",
            NODE,
            agent(&run, "not-a-terminal", pid),
        ),
        (
            "reconciliation pending",
            r#"{"reconciliation_pending": true}"#,
            NODE,
            reported(),
        ),
        (
            "encoded provisional resume",
            r#""{\"daemon_stop_resume_phase\": \"runtime_persisted\"}""#,
            NODE,
            reported(),
        ),
    ];
    for (case, metadata, machine, agent) in cases {
        let Some(fixture) = spawn_fixture("running", metadata, "pending").await? else {
            return Ok(());
        };
        let before = fixture.spawn_rows().await?;
        let applied = apply_spawn_identity(&fixture.pool, machine, &agent, HOST_EPOCH).await?;
        assert_eq!(applied, None, "{case}");
        assert_eq!(fixture.spawn_rows().await?, before, "{case}");
    }
    Ok(())
}

/// A finished run whose terminal already exited changes nothing and reports nothing.
#[tokio::test]
async fn spawn_identity_for_a_finished_run_and_exited_terminal_changes_nothing() -> Result<()> {
    for run_status in ["success", "cancelled"] {
        let Some(fixture) = spawn_fixture(run_status, "{}", "exited").await? else {
            return Ok(());
        };
        let before = fixture.spawn_rows().await?;
        let applied = apply_spawn_identity(&fixture.pool, NODE, &reported(), HOST_EPOCH).await?;
        assert_eq!(applied, None, "{run_status}");
        assert_eq!(fixture.spawn_rows().await?, before, "{run_status}");
    }
    Ok(())
}

/// Ruling ee5b6b34: a pid the run's column cannot hold fails the report, as the runtime write
/// raises in Python, and nothing is written, so the terminal stays pending.
#[tokio::test]
async fn oversized_pid_fails_the_report_without_writing() -> Result<()> {
    let Some(fixture) = spawn_fixture("running", "{}", "pending").await? else {
        return Ok(());
    };
    let before = fixture.spawn_rows().await?;
    let oversized = agent(
        &RUN.to_string(),
        &TERM.to_string(),
        u64::from(i32::MAX.unsigned_abs()) + 1,
    );
    let applied = apply_spawn_identity(&fixture.pool, NODE, &oversized, HOST_EPOCH).await;
    assert!(
        matches!(applied, Err(SpawnIdentityError::PidOutOfRange)),
        "{applied:?}"
    );
    assert_eq!(fixture.spawn_rows().await?, before);
    Ok(())
}

const DIED: &str = "terminal session died unexpectedly";
const FIXTURE_PROVIDER: &str = "reconcile-fixture-provider";
const COMPLETED_TURN: &str =
    r#"{"generation": 3, "turn_state": "terminal", "disposition": "completed"}"#;

fn absent(machine_id: Uuid, run_id: Uuid, terminal_id: Uuid) -> AbsentTerminal {
    AbsentTerminal {
        machine_id,
        run_id,
        terminal_id,
    }
}

/// Inputs under which every terminal death reads as `Died`.
fn died_inputs() -> DeadReasonInputs {
    DeadReasonInputs {
        hub_machine_id: HUB,
        completion_unsettled: false,
        exits_without_session_end: |_| false,
    }
}

/// Inputs under which only the fixture provider exits without SessionEnd.
fn fixture_provider_inputs(completion_unsettled: bool) -> DeadReasonInputs {
    DeadReasonInputs {
        hub_machine_id: HUB,
        completion_unsettled,
        exits_without_session_end: |source| source == FIXTURE_PROVIDER,
    }
}

/// A running run of the fixture provider with a live terminal and `CHILD` bound to it.
async fn provider_fixture(metadata: &str) -> Result<Option<Fixture>> {
    let Some(fixture) = Fixture::new("running", metadata, "live").await? else {
        return Ok(None);
    };
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET provider = '{FIXTURE_PROVIDER}' WHERE id = '{RUN}'"
        ))
        .await?;
    Ok(Some(fixture))
}

fn stopped(stopped: bool) -> ReplyResult {
    ReplyResult::StopExact(StopExactResult {
        status: if stopped {
            StopExactStatus::Stopped
        } else {
            StopExactStatus::Unproven
        },
        observed_host_epoch: Some("reconcile-effects-host".to_owned()),
    })
}

fn failure(code: &str) -> EffectFailure {
    EffectFailure {
        code: code.to_owned(),
        stage: None,
    }
}

fn settled(
    terminal_changed: bool,
    dead: Option<DeadTerminalReason>,
    run_failed: bool,
) -> AbsentSettled {
    AbsentSettled {
        terminal_changed,
        dead,
        run_failed,
    }
}

#[tokio::test]
async fn absent_started_terminal_and_run_remain_pending_for_proof() -> Result<()> {
    for terminal_state in ["live", "orphaned"] {
        let Some(fixture) = Fixture::new("running", "{}", terminal_state).await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        let applied = apply_absent_started(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            fixture.attempt_generation().await?,
            died_inputs(),
        )
        .await?;
        assert_eq!(applied, None, "{terminal_state}");
        assert_eq!(fixture.rows().await?, before, "{terminal_state}");
    }
    Ok(())
}

#[tokio::test]
async fn absent_started_leaves_an_inactive_run_and_its_terminal_untouched() -> Result<()> {
    for run_status in ["success", "error", "cancelled", "queued"] {
        let Some(fixture) = Fixture::new(run_status, "{}", "live").await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        let applied = apply_absent_started(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            fixture.attempt_generation().await?,
            died_inputs(),
        )
        .await?;
        assert_eq!(applied, None, "{run_status}");
        assert_eq!(fixture.rows().await?, before, "{run_status}");
    }
    Ok(())
}

/// The recorded CLI exit, like an absent report, supplies no process-group witness.
#[tokio::test]
async fn absent_started_keeps_an_active_run_after_its_terminal_exited() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "exited").await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    let applied = apply_absent_started(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn a_repeated_absence_changes_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new("error", "{}", "exited").await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    let applied = apply_absent_started(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn proven_stop_names_a_last_turn_that_ended_without_completing() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture
        .lifecycle(
            r#"{"generation": 3, "turn_state": "terminal", "disposition": "user_interrupted"}"#,
        )
        .await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        fixture_provider_inputs(false),
    )
    .await?;
    assert_eq!(
        applied,
        Some(settled(
            true,
            Some(DeadTerminalReason::EndedWithoutCompleting(
                TurnDisposition::UserInterrupted
            )),
            true
        ))
    );
    let rows = fixture.rows().await?;
    assert_eq!(
        rows.run_error.as_deref(),
        Some("agent exited after its last turn ended without completing (user_interrupted)")
    );
    assert_eq!(rows.run_status, "error");
    Ok(())
}

#[tokio::test]
async fn proven_stop_fails_a_completion_that_did_not_settle() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        fixture_provider_inputs(true),
    )
    .await?;
    assert_eq!(
        applied,
        Some(settled(
            true,
            Some(DeadTerminalReason::CompletionUnsettled),
            true
        ))
    );
    let rows = fixture.rows().await?;
    assert_eq!(
        rows.run_error.as_deref(),
        Some("agent exited after its last turn completed, but its completion did not settle")
    );
    Ok(())
}

/// The caller still owns completion when the run has a clean exit or a pending termination.
#[tokio::test]
async fn proven_stop_preserves_clean_exit_and_termination_ownership() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        fixture_provider_inputs(false),
    )
    .await?;
    assert_eq!(
        applied,
        Some(settled(
            true,
            Some(DeadTerminalReason::CompleteRun {
                attested_turns: Some(3)
            }),
            false
        ))
    );
    let on_hub = DeadReasonInputs {
        hub_machine_id: NODE,
        ..fixture_provider_inputs(false)
    };
    let again = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        on_hub,
    )
    .await?;
    assert_eq!(
        again,
        Some(settled(
            false,
            Some(DeadTerminalReason::CompleteRun {
                attested_turns: None
            }),
            false
        ))
    );
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET pending_terminal_action = 'complete' WHERE id = '{RUN}'"
        ))
        .await?;
    let owned = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        fixture_provider_inputs(true),
    )
    .await?;
    assert_eq!(
        owned,
        Some(settled(
            false,
            Some(DeadTerminalReason::AwaitTerminationOwner),
            false
        ))
    );
    assert_eq!(
        fixture.rows().await?,
        Rows {
            terminal_state: "exited".to_owned(),
            ..before
        }
    );
    Ok(())
}

/// Each case reads one dead-reason input from the locked rows; every one of them makes the
/// fixture provider's clean exit read as a death.
#[tokio::test]
async fn dead_reason_inputs_read_from_the_rows_fail_safe() -> Result<()> {
    let interactive = r#""{\"execution_mode\": \"interactive\"}""#;
    let unbind = format!("UPDATE sessions SET agent_run_id = NULL WHERE id = '{CHILD}'");
    let cases: [(&str, &str, &str, Option<&str>); 9] = [
        (
            "interactive in encoded metadata",
            interactive,
            "",
            Some(COMPLETED_TURN),
        ),
        (
            "child not bound to this run",
            "{}",
            &unbind,
            Some(COMPLETED_TURN),
        ),
        ("no attention row", "{}", "", None),
        (
            "open turn",
            "{}",
            "",
            Some(r#"{"generation": 3, "turn_state": "open", "disposition": "completed"}"#),
        ),
        (
            "generation zero",
            "{}",
            "",
            Some(r#"{"generation": 0, "turn_state": "terminal", "disposition": "completed"}"#),
        ),
        (
            "fractional generation",
            "{}",
            "",
            Some(r#"{"generation": 3.5, "turn_state": "terminal", "disposition": "completed"}"#),
        ),
        (
            "negative generation",
            "{}",
            "",
            Some(r#"{"generation": -1, "turn_state": "terminal", "disposition": "completed"}"#),
        ),
        (
            "generation above u32",
            "{}",
            "",
            Some(
                r#"{"generation": 4294967296, "turn_state": "terminal", "disposition": "completed"}"#,
            ),
        ),
        (
            "unknown disposition",
            "{}",
            "",
            Some(r#"{"generation": 3, "turn_state": "terminal", "disposition": "finished"}"#),
        ),
    ];
    for (case, metadata, setup, lifecycle) in cases {
        let Some(fixture) = provider_fixture(metadata).await? else {
            return Ok(());
        };
        if !setup.is_empty() {
            fixture.setup(setup).await?;
        }
        if let Some(lifecycle) = lifecycle {
            fixture.lifecycle(lifecycle).await?;
        }
        let applied = apply_fence_stopped(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            fixture.attempt_generation().await?,
            Ok(&stopped(true)),
            fixture_provider_inputs(false),
        )
        .await?;
        assert_eq!(
            applied,
            Some(settled(true, Some(DeadTerminalReason::Died), true)),
            "{case}"
        );
        assert_eq!(
            fixture.rows().await?.run_error.as_deref(),
            Some(DIED),
            "{case}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn refused_absent_settlements_change_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    for (case, row) in [
        ("foreign machine", absent(HUB, RUN, TERM)),
        (
            "terminal bound to another run",
            absent(NODE, OTHER_RUN, TERM),
        ),
        ("unknown terminal", absent(NODE, RUN, UNKNOWN)),
        ("unknown run", absent(NODE, UNKNOWN, TERM)),
    ] {
        let started = apply_absent_started(
            &fixture.pool,
            sink(),
            row,
            fixture.attempt_generation().await?,
            died_inputs(),
        )
        .await?;
        assert_eq!(started, None, "{case}");
        let fenced = apply_fence_stopped(
            &fixture.pool,
            sink(),
            row,
            fixture.attempt_generation().await?,
            Ok(&stopped(true)),
            died_inputs(),
        )
        .await?;
        assert_eq!(fenced, None, "{case}");
        assert_eq!(fixture.rows().await?, before, "{case}");
    }
    for metadata in [
        r#"{"reconciliation_pending": true}"#,
        r#""{\"daemon_stop_resume_phase\": \"prepared\"}""#,
    ] {
        let Some(fixture) = Fixture::new("running", metadata, "live").await? else {
            return Ok(());
        };
        let before = fixture.rows().await?;
        let row = absent(NODE, RUN, TERM);
        let attempt = fixture.attempt_generation().await?;
        let started =
            apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?;
        let fenced = apply_fence_stopped(
            &fixture.pool,
            sink(),
            row,
            attempt,
            Ok(&stopped(true)),
            died_inputs(),
        )
        .await?;
        assert_eq!(started, None, "{metadata}");
        assert_eq!(fenced, None, "{metadata}");
        assert_eq!(fixture.rows().await?, before, "{metadata}");
    }
    Ok(())
}

/// An absence for a superseded terminal carries no proof about either terminal.
#[tokio::test]
async fn an_absence_of_a_terminal_the_run_moved_off_leaves_both_untouched() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    fixture.move_run_to_other_terminal().await?;
    let before = fixture.rows().await?;
    let applied = apply_absent_started(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(
        fixture.other_terminal().await?,
        ("pending".to_owned(), Some(RUN))
    );
    Ok(())
}

/// Proof for an old terminal cannot settle the run after it moves to a replacement (#27047).
#[tokio::test]
async fn exact_stop_proof_of_a_terminal_the_run_moved_off_leaves_the_run_untouched() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    fixture.move_run_to_other_terminal().await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(
        fixture.other_terminal().await?,
        ("pending".to_owned(), Some(RUN))
    );
    Ok(())
}

#[tokio::test]
async fn exact_stop_settles_sole_reverse_binding_without_forward_pointer() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET terminal_id = NULL WHERE id = '{RUN}'"
        ))
        .await?;
    let settled_stop = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    let rows = fixture.rows().await?;
    assert_eq!(rows.terminal_state, "exited");
    assert_eq!(rows.run_status, "error");
    assert_eq!(rows.run_error.as_deref(), Some(DIED));
    assert_eq!(rows.session_status, "expired");
    assert_eq!(
        settled_stop,
        Some(settled(true, Some(DeadTerminalReason::Died), true))
    );
    assert_untouched_sibling(&rows);
    Ok(())
}

#[tokio::test]
async fn exact_stop_refuses_two_reverse_bindings_without_forward_pointer() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    assert_refuses_two_reverse_bindings_without_forward_pointer(&fixture, "pending", NODE).await?;
    assert_eq!(
        fixture.other_terminal().await?,
        ("pending".to_owned(), Some(RUN))
    );
    Ok(())
}

#[tokio::test]
async fn exact_stop_refuses_exited_foreign_second_binding_without_forward_pointer() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    assert_refuses_two_reverse_bindings_without_forward_pointer(&fixture, "exited", HUB).await?;
    assert_eq!(
        fixture.other_terminal().await?,
        ("exited".to_owned(), Some(RUN))
    );
    Ok(())
}

async fn assert_refuses_two_reverse_bindings_without_forward_pointer(
    fixture: &Fixture,
    other_state: &str,
    other_machine: Uuid,
) -> Result<()> {
    fixture.move_run_to_other_terminal().await?;
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET terminal_id = NULL WHERE id = '{RUN}';
             UPDATE terminals SET state = '{other_state}', machine_id = '{other_machine}'
             WHERE id = '{OTHER_TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn exact_stop_refuses_foreign_reverse_binding_without_forward_pointer() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET terminal_id = NULL WHERE id = '{RUN}';
             UPDATE terminals SET machine_id = '{HUB}' WHERE id = '{TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn exact_stop_proof_cannot_settle_a_pending_terminal_without_identity() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "pending").await? else {
        return Ok(());
    };
    let attempt = fixture.attempt_generation().await?;
    let before = fixture.rows().await?;
    let proof = stopped(true);
    let unwitnessed = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        attempt,
        Ok(&proof),
        died_inputs(),
    )
    .await?;
    assert_eq!(unwitnessed, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn exact_stop_proof_requires_a_matching_original_epoch() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let attempt = fixture.attempt_generation().await?;
    let before = fixture.rows().await?;
    let other_epoch = ReplyResult::StopExact(StopExactResult {
        status: StopExactStatus::Stopped,
        observed_host_epoch: Some("another-epoch".to_owned()),
    });
    let mismatch = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        attempt,
        Ok(&other_epoch),
        died_inputs(),
    )
    .await?;
    assert_eq!(mismatch, None);
    assert_eq!(fixture.rows().await?, before);

    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
            &[&TERM],
        )
        .await?;
    let newer = fixture.rows().await?;
    let superseded = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        attempt,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(superseded, None);
    assert_eq!(fixture.rows().await?, newer);

    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    let rows = fixture.rows().await?;
    assert_eq!(rows.terminal_state, "exited");
    assert_eq!(
        applied,
        Some(settled(true, Some(DeadTerminalReason::Died), true))
    );
    assert_eq!(rows.run_status, "error");
    assert_eq!(rows.run_error.as_deref(), Some(DIED));
    assert_eq!(rows.session_status, "expired");
    assert_untouched_sibling(&rows);
    Ok(())
}

#[tokio::test]
async fn an_unproven_fence_changes_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "pending").await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    let attempt = fixture.attempt_generation().await?;
    let not_stopped = stopped(false);
    let empty = ReplyResult::Empty(EmptyResult {});
    let unavailable = failure("node_routing_unavailable");
    let lost = failure("node_reply_lost");
    let bare_not_found = failure("not_found");
    for (case, reply) in [
        ("stopped false", Ok(&not_stopped)),
        ("other result", Ok(&empty)),
        ("routing unavailable", Err(&unavailable)),
        ("reply lost", Err(&lost)),
        (
            "legacy not_found has no exact host proof",
            Err(&bare_not_found),
        ),
    ] {
        let applied = apply_fence_stopped(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            attempt,
            reply,
            died_inputs(),
        )
        .await?;
        assert_eq!(applied, None, "{case}");
        assert_eq!(fixture.rows().await?, before, "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn runtime_cutoff_without_a_binding_refuses_first_issuance() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "pending").await? else {
        return Ok(());
    };
    let mut client = fixture.pool.get().await?;
    let cutoff = client.transaction().await?;
    cutoff
        .batch_execute("SET LOCAL ROLE gobby_daemon_runtime")
        .await?;
    let result = cutoff
        .query_one(
            "SELECT gobby_agent_auth.force_revoke_principal($1)",
            &[&RUN],
        )
        .await?;
    assert_eq!(result.get::<_, i32>(0), 0);
    cutoff.commit().await?;

    let issuance = client.transaction().await?;
    issuance
        .batch_execute("SET LOCAL ROLE gobby_daemon_runtime")
        .await?;
    let error = issuance
        .query_one(
            "SELECT * FROM gobby_agent_auth.issue_principal(
                $1, 'agent_run', $2, $1, $3, clock_timestamp() + interval '10 minutes',
                'fixture-password', NULL)",
            &[&RUN, &CHILD, &NODE],
        )
        .await
        .expect_err("a committed cutoff must block first issuance");
    assert_eq!(error.code().map(|code| code.code()), Some("42501"));
    issuance.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn runtime_binding_read_includes_the_same_run_under_another_execution_id() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "pending").await? else {
        return Ok(());
    };
    let alternate_execution = Uuid::new_v4();
    let mut client = fixture.pool.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .batch_execute("SET LOCAL ROLE gobby_daemon_runtime")
        .await?;
    transaction
        .query_one(
            "SELECT * FROM gobby_agent_auth.issue_principal(
                $1, 'agent_run', $2, $3, $4, clock_timestamp() + interval '10 minutes',
                'fixture-password', NULL)",
            &[&RUN, &CHILD, &RUN, &NODE],
        )
        .await?;
    // Only stored history can hold such a binding, so the issuer role seeds it.
    transaction
        .batch_execute("SET LOCAL ROLE gobby_agent_issuer")
        .await?;
    transaction
        .execute(
            "UPDATE gobby_agent_auth.principal_bindings SET managed_execution_id = $1
             WHERE agent_run_id = $2",
            &[&alternate_execution, &RUN],
        )
        .await?;
    transaction
        .batch_execute("SET LOCAL ROLE gobby_daemon_runtime")
        .await?;
    let row = transaction
        .query_one(
            "SELECT managed_execution_id FROM gobby_agent_auth.list_active_principals()
             WHERE agent_run_id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), alternate_execution);
    transaction.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn absent_started_without_full_authority_proof_stays_pending() -> Result<()> {
    if let Some(marker) = absent_started_without_authority_proof(None).await? {
        assert_eq!(marker["workspace_held"], true);
    }
    Ok(())
}

#[tokio::test]
async fn absent_started_with_a_roleless_alternate_binding_stays_pending() -> Result<()> {
    if let Some(marker) = absent_started_without_authority_proof(Some(false)).await? {
        assert_eq!(marker["workspace_held"], true);
    }
    Ok(())
}

#[tokio::test]
async fn absent_started_with_recoverable_alternate_history_stays_pending() -> Result<()> {
    if let Some(marker) = absent_started_without_authority_proof(Some(true)).await? {
        assert_eq!(marker["workspace_held"], true);
    }
    Ok(())
}

async fn absent_started_without_authority_proof(
    alternate_binding_revoked: Option<bool>,
) -> Result<Option<serde_json::Value>> {
    let Some(fixture) = Fixture::new("running", r#"{"fixture":true}"#, "live").await? else {
        return Ok(None);
    };
    let mut client = fixture.pool.get().await?;
    let alternate = alternate_binding_revoked.map(|revoked| (Uuid::new_v4(), revoked));
    if let Some((execution, revoked)) = alternate {
        // Only fixture seeding uses the issuer role. The assertions use runtime readers.
        let seed = client.transaction().await?;
        seed.batch_execute("SET LOCAL ROLE gobby_agent_issuer")
            .await?;
        seed.execute(
            "INSERT INTO gobby_agent_auth.principal_bindings (
                    role_name, owner_kind, managed_execution_id, agent_run_id, session_id,
                    project_id, issuing_machine_id, expires_at, revoked_at, credential_generation
                 ) VALUES (
                    'fixture-absent-role', 'agent_run', $1, $2, $3, $4, $5,
                    clock_timestamp() + interval '10 minutes',
                    CASE WHEN $6 THEN clock_timestamp() END, 1
                 )",
            &[&execution, &RUN, &CHILD, &PROJECT, &NODE, &revoked],
        )
        .await?;
        seed.commit().await?;
    }
    let read = client.transaction().await?;
    read.batch_execute("SET LOCAL ROLE gobby_daemon_runtime")
        .await?;
    let canonical_rows = read
        .query_one(
            "SELECT count(*) FROM gobby_agent_auth.list_active_principals()
             WHERE managed_execution_id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(canonical_rows.get::<_, i64>(0), 0);
    if let Some((execution, revoked)) = alternate {
        let active_rows = read
            .query_one(
                "SELECT count(*) FROM gobby_agent_auth.list_active_principals()
                 WHERE managed_execution_id = $1",
                &[&execution],
            )
            .await?;
        assert_eq!(active_rows.get::<_, i64>(0), 0);
        let recoverable = read
            .query_opt(
                "SELECT agent_run_id FROM gobby_agent_auth.recoverable_agent_principals($1)
                 WHERE managed_execution_id = $2",
                &[&NODE, &execution],
            )
            .await?;
        assert_eq!(
            recoverable.map(|row| row.get::<_, Uuid>(0)),
            revoked.then_some(RUN)
        );
    }
    read.rollback().await?;
    drop(client);
    let attempt = fixture.attempt_generation().await?;

    for _ in 0..2 {
        let effect = apply_absent_started(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            attempt,
            died_inputs(),
        )
        .await?;
        assert_eq!(effect, None);
        let rows = fixture.rows().await?;
        assert_eq!(rows.run_status, "running");
        assert!(!rows.run_completed);
        assert_eq!(rows.session_status, "active");
        assert_untouched_sibling(&rows);
    }

    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT resume_metadata_json::text FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    let metadata: serde_json::Value = serde_json::from_str(&row.get::<_, String>(0))?;
    assert_eq!(metadata["fixture"], true);
    let marker = &metadata["remote_stop"];
    assert_eq!(marker["run_id"], RUN.to_string());
    Ok(Some(marker.clone()))
}

/// Ruling 6032d3d7 (B): a proof taken before a respawn must not fail the new attempt.
#[tokio::test]
async fn a_fence_proof_from_before_a_respawn_changes_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let snapshot_attempt = fixture.attempt_generation().await?;
    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        snapshot_attempt,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

/// Ruling 01cdae0d: an absence seen before a respawn must not settle the new attempt.
#[tokio::test]
async fn an_absence_from_before_a_respawn_changes_nothing() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let snapshot_attempt = fixture.attempt_generation().await?;
    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let applied = apply_absent_started(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        snapshot_attempt,
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

/// Ruling 6032d3d7 (A): a proven fence cleans up the active run even when the pending
/// row already started in the same attempt.
#[tokio::test]
async fn a_proven_fence_still_fails_an_active_run_after_its_terminal_started() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let attempt = fixture.attempt_generation().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        attempt,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(
        applied,
        Some(settled(true, Some(DeadTerminalReason::Died), true))
    );
    let rows = fixture.rows().await?;
    assert_eq!(rows.terminal_state, "exited");
    assert_eq!(rows.run_error.as_deref(), Some(DIED));
    assert_untouched_sibling(&rows);
    Ok(())
}

/// Records what a clean exit hands off and releases.
#[derive(Default)]
struct CleanExitOwners {
    completions: Mutex<usize>,
    releases: Mutex<Vec<SessionEndRelease>>,
}

impl CompletionDelivery for CleanExitOwners {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            *self.completions.lock().unwrap() += 1;
            Ok(())
        })
    }
}

impl SessionEndReleases for CleanExitOwners {
    fn release(&self, request: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.releases.lock().unwrap().push(request);
            Ok(())
        })
    }
}

impl CleanExitOwners {
    fn completions(&self) -> usize {
        *self.completions.lock().unwrap()
    }

    fn releases(&self) -> Vec<SessionEndRelease> {
        self.releases.lock().unwrap().clone()
    }
}

const CLEAN_SUMMARY: &str = "fixture clean exit summary";

/// Facts for a clean exit with one tool call, a session summary and no turns of its own;
/// the clean exit's attested turns decide the turn count.
fn clean_facts(dead: DeadReasonInputs) -> CleanExitFacts<'static> {
    CleanExitFacts {
        dead,
        facts: SessionEndFacts {
            session: ResultSources {
                summary_markdown: Some(CLEAN_SUMMARY),
                last_assistant_content: None,
            },
            message_fallback: None,
            refreshed: None,
            run_counters: [1, 0],
            session_counters: [0, 0],
            transcript_counters: None,
            transcript_cut: false,
            attested_turns: 0,
            closed_task: None,
            incomplete_step: None,
        },
        sandbox_violations: None,
        held_terminals: &[],
    }
}

/// The fixture provider's run after a completed turn and a recorded terminal exit.
async fn clean_exit_fixture() -> Result<Option<Fixture>> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(None);
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    fixture
        .setup(&format!(
            "UPDATE terminals SET state = 'exited' WHERE id = '{TERM}'"
        ))
        .await?;
    Ok(Some(fixture))
}

async fn run_result(fixture: &Fixture) -> Result<(Option<String>, i32, i32)> {
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT result, tool_calls_count, turns_used FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

fn session_end_set() -> Vec<SessionEndRelease> {
    vec![
        SessionEndRelease::Worktrees { session_id: CHILD },
        SessionEndRelease::RunClone { run_id: RUN },
        SessionEndRelease::DispatchMutex { run_id: RUN },
        SessionEndRelease::SpawnLeaseMarker { run_id: RUN },
        SessionEndRelease::StepInstances { session_id: CHILD },
        SessionEndRelease::Sandbox { run_id: RUN },
    ]
}

async fn complete_clean_exit(
    fixture: &Fixture,
    owners: &CleanExitOwners,
    end: CleanExitFacts<'_>,
) -> Result<Option<CleanExit>> {
    Ok(apply_clean_exit(
        &fixture.pool,
        owners,
        sink(),
        owners,
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        end,
    )
    .await?)
}

/// Admit the fixture's clean exit; the admission commits before the caller settles it.
async fn admit_fixture_exit(fixture: &Fixture) -> Result<Option<CleanExitAdmission<'static>>> {
    Ok(admit_clean_exit(
        &fixture.pool,
        absent(NODE, RUN, TERM),
        fixture.attempt_generation().await?,
        clean_facts(fixture_provider_inputs(false)),
    )
    .await?)
}

#[tokio::test]
async fn a_clean_exit_completes_the_run_and_releases_the_session_end_set() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let owners = CleanExitOwners::default();
    let applied = complete_clean_exit(
        &fixture,
        &owners,
        clean_facts(fixture_provider_inputs(false)),
    )
    .await?;
    assert_eq!(
        applied,
        Some(CleanExit {
            outcome: EndedRunOutcome::Terminated {
                status: RunStatus::Success
            },
            unsettled: false,
        })
    );
    let rows = fixture.rows().await?;
    assert_eq!(rows.run_status, "success");
    assert_eq!(rows.run_error, None);
    assert!(rows.run_completed);
    assert_eq!(rows.terminal_state, "exited");
    assert_untouched_sibling(&rows);
    // The node attested the three turns its forwarded hooks began.
    assert_eq!(
        run_result(&fixture).await?,
        (Some(CLEAN_SUMMARY.to_owned()), 1, 3)
    );
    assert_eq!(owners.completions(), 1);
    assert_eq!(owners.releases(), session_end_set());
    Ok(())
}

#[tokio::test]
async fn a_cli_exit_cannot_release_an_unproven_remote_stop_hold() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let row = absent(NODE, RUN, TERM);
    let attempt = fixture.attempt_generation().await?;
    let inputs = fixture_provider_inputs(false);
    assert_eq!(
        apply_absent_started(&fixture.pool, sink(), row, attempt, inputs).await?,
        None
    );
    fixture
        .setup(&format!(
            "UPDATE terminals SET state = 'exited' WHERE id = '{TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let owners = CleanExitOwners::default();
    let applied = complete_clean_exit(&fixture, &owners, clean_facts(inputs)).await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_sweep_cannot_settle_a_run_with_an_unproven_remote_stop_hold() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    assert_eq!(
        apply_absent_started(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            fixture.attempt_generation().await?,
            died_inputs(),
        )
        .await?,
        None
    );
    let before = fixture.rows().await?;
    assert!(!apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn an_absent_orphaned_terminal_places_a_hold_before_sweep() -> Result<()> {
    absence_holds_before_sweep("orphaned").await?;
    Ok(())
}

#[tokio::test]
async fn an_absent_exited_terminal_without_group_proof_places_a_hold_before_sweep() -> Result<()> {
    absence_holds_before_sweep("exited").await?;
    Ok(())
}

async fn absence_holds_before_sweep(state: &str) -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", state).await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    let attempt = fixture.attempt_generation().await?;
    let settled = apply_absent_started(
        &fixture.pool,
        sink(),
        absent(NODE, RUN, TERM),
        attempt,
        died_inputs(),
    )
    .await?;
    assert_eq!(settled, None);
    let marker = remote_stop_marker(&fixture).await?;
    let swept = apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?;
    let marker = marker.expect("absence without process-group proof needs a workspace hold");
    assert_eq!(marker["run_id"], RUN.to_string());
    assert_eq!(marker["machine_id"], NODE.to_string());
    assert_eq!(marker["terminal_id"], TERM.to_string());
    assert_eq!(marker["attempt_generation"], attempt);
    assert_eq!(marker["expected_host_epoch"], "reconcile-effects-host");
    assert_eq!(marker["workspace_held"], true);
    assert_eq!(marker["terminal_stop_pending"], true);
    assert!(!swept);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

async fn remote_stop_marker(fixture: &Fixture) -> Result<Option<serde_json::Value>> {
    let client = fixture.pool.get().await?;
    let marker: Option<String> = client
        .query_one(
            "SELECT (resume_metadata_json -> 'remote_stop')::text
             FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?
        .get(0);
    Ok(marker.as_deref().map(serde_json::from_str).transpose()?)
}

#[tokio::test]
async fn a_malformed_remote_stop_marker_blocks_sweep() -> Result<()> {
    held_metadata_blocks_sweep(r#"{"remote_stop": []}"#).await?;
    Ok(())
}

#[tokio::test]
async fn a_nonboolean_workspace_hold_blocks_sweep() -> Result<()> {
    let metadata = serde_json::json!({
        "remote_stop": {
            "run_id": RUN,
            "machine_id": NODE,
            "terminal_id": TERM,
            "attempt_generation": 1,
            "expected_host_epoch": "reconcile-effects-host",
            "workspace_held": "true",
        }
    });
    held_metadata_blocks_sweep(&metadata.to_string()).await?;
    Ok(())
}

#[tokio::test]
async fn unreadable_legacy_metadata_blocks_sweep() -> Result<()> {
    held_metadata_blocks_sweep(r#""{remote_stop""#).await?;
    Ok(())
}

async fn held_metadata_blocks_sweep(metadata: &str) -> Result<()> {
    let Some(fixture) = Fixture::new("running", metadata, "exited").await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    assert!(!apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?);
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn a_missing_hold_row_rolls_back_the_fenced_transaction() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let result = fixture
        .pool
        .fenced_transaction(None, async |tx| {
            tx.execute(
                "UPDATE agent_runs SET prompt = 'rollback witness' WHERE id = $1",
                &[&RUN],
            )
            .await?;
            let terminal = gobby_terminals::repository::get_for_update(tx, TERM)
                .await?
                .expect("seeded terminal");
            gobby_agents::remote_stop::hold_in(tx, UNKNOWN, &terminal).await
        })
        .await;
    let client = fixture.pool.get().await?;
    let prompt: String = client
        .query_one("SELECT prompt FROM agent_runs WHERE id = $1", &[&RUN])
        .await?
        .get(0);
    assert!(result.is_err(), "the hold writer found no run to update");
    assert_eq!(prompt, "fixture");
    Ok(())
}

#[tokio::test]
async fn rewriting_an_equal_hold_is_idempotent_but_an_unequal_hold_is_refused() -> Result<()> {
    let Some(fixture) = Fixture::new("running", r#"{"unrelated": true}"#, "live").await? else {
        return Ok(());
    };
    let row = absent(NODE, RUN, TERM);
    let attempt = fixture.attempt_generation().await?;
    assert_eq!(
        apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?,
        None
    );
    let original = remote_stop_marker(&fixture).await?;
    assert!(original.is_some());
    assert_eq!(
        apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?,
        None
    );
    assert_eq!(remote_stop_marker(&fixture).await?, original);

    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{TERM}'"
        ))
        .await?;
    let current_attempt = fixture.attempt_generation().await?;
    let result =
        apply_absent_started(&fixture.pool, sink(), row, current_attempt, died_inputs()).await;
    assert!(
        result.is_err(),
        "a hold for another attempt cannot confirm the write"
    );
    assert_eq!(remote_stop_marker(&fixture).await?, original);
    Ok(())
}

#[tokio::test]
async fn a_malformed_remote_stop_marker_blocks_clean_exit_admission() -> Result<()> {
    let Some(fixture) = provider_fixture(r#"{"remote_stop": []}"#).await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let before = fixture.rows().await?;
    assert!(admit_fixture_exit(&fixture).await?.is_none());
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test]
async fn a_malformed_hold_after_admission_blocks_clean_exit_settlement() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let admitted = admit_fixture_exit(&fixture)
        .await?
        .context("the clean exit was admitted before the malformed hold")?;
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET resume_metadata_json = '{{\"remote_stop\": []}}' WHERE id = '{RUN}'"
        ))
        .await?;
    assert_eq!(
        remote_stop_marker(&fixture).await?,
        Some(serde_json::json!([]))
    );
    let before = fixture.rows().await?;
    let owners = CleanExitOwners::default();
    settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admitted).await?;
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

#[tokio::test]
async fn exact_proof_leaves_the_workspace_held_while_authority_is_uncertain() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let row = absent(NODE, RUN, TERM);
    let attempt = fixture.attempt_generation().await?;
    assert_eq!(
        apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?,
        None
    );
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        row,
        attempt,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    let marker = remote_stop_marker(&fixture)
        .await?
        .context("authority is still uncertain, so the workspace stays held")?;
    assert_eq!(marker["terminal_stop_pending"], false);
    assert_eq!(marker["workspace_held"], true);
    assert_eq!(fixture.rows().await?, before);
    assert!(!apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?);
    Ok(())
}

#[tokio::test]
async fn exact_proof_of_a_new_attempt_keeps_the_prior_attempts_workspace_hold() -> Result<()> {
    let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
        return Ok(());
    };
    let row = absent(NODE, RUN, TERM);
    let attempt = fixture.attempt_generation().await?;
    assert_eq!(
        apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?,
        None
    );
    let marker = remote_stop_marker(&fixture).await?;
    assert!(marker.is_some());
    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{TERM}'"
        ))
        .await?;
    let before = fixture.rows().await?;
    let applied = apply_fence_stopped(
        &fixture.pool,
        sink(),
        row,
        fixture.attempt_generation().await?,
        Ok(&stopped(true)),
        died_inputs(),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(remote_stop_marker(&fixture).await?, marker);
    assert_eq!(fixture.rows().await?, before);
    assert!(!apply_sweep_cleanup(&fixture.pool, sink(), NODE, RUN).await?);
    Ok(())
}

#[tokio::test]
async fn a_hold_after_clean_exit_admission_prevents_completion_and_release() -> Result<()> {
    let Some(fixture) = provider_fixture("{}").await? else {
        return Ok(());
    };
    fixture.lifecycle(COMPLETED_TURN).await?;
    let admitted = admit_fixture_exit(&fixture)
        .await?
        .context("the clean exit was admitted before the hold")?;
    assert_eq!(
        apply_absent_started(
            &fixture.pool,
            sink(),
            absent(NODE, RUN, TERM),
            fixture.attempt_generation().await?,
            fixture_provider_inputs(false),
        )
        .await?,
        None
    );
    let before = fixture.rows().await?;
    let owners = CleanExitOwners::default();
    settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admitted).await?;
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

#[tokio::test]
async fn an_absent_report_admitted_without_a_current_lease_cannot_write_a_hold() -> Result<()> {
    for superseded in [false, true] {
        let Some(fixture) = Fixture::new("running", "{}", "live").await? else {
            return Ok(());
        };
        let attempt = fixture.attempt_generation().await?;
        let admission = fixture.pool.capture_fence();
        let active = if superseded {
            fixture
                .setup("UPDATE deployment_runtime SET fencing_epoch = 2")
                .await?;
            let replacement = WriteFence::new(DEPLOYMENT, 2);
            fixture.pool.rebind_fence(replacement.clone());
            replacement
        } else {
            fixture.pool.revoke_fence();
            WriteFence::new(DEPLOYMENT, 1)
        };
        let row = absent(NODE, RUN, TERM);
        let before = fixture.rows().await?;
        let apply = apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs());
        let effect = if superseded {
            // In-flight work retains its admitted epoch, which PostgreSQL now rejects.
            admission.scope(apply).await
        } else {
            apply.await
        };
        assert!(effect.is_err(), "superseded={superseded}");
        assert_eq!(fixture.rows().await?, before, "superseded={superseded}");
        let client = fixture.pool.get().await?;
        let read_marker = "SELECT (resume_metadata_json -> 'remote_stop')::text
                           FROM agent_runs WHERE id = $1";
        assert!(
            client
                .query_one(read_marker, &[&RUN])
                .await?
                .get::<_, Option<String>>(0)
                .is_none()
        );
        fixture.pool.rebind_fence(active);
        assert_eq!(
            apply_absent_started(&fixture.pool, sink(), row, attempt, died_inputs()).await?,
            None,
        );
        assert!(
            client
                .query_one(read_marker, &[&RUN])
                .await?
                .get::<_, Option<String>>(0)
                .is_some()
        );
    }
    Ok(())
}

/// The decision, not the clean exit, chooses the outcome: an incomplete step workflow fails
/// the run with its reason.
#[tokio::test]
async fn a_clean_exit_fails_a_run_its_decision_fails() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let owners = CleanExitOwners::default();
    let mut end = clean_facts(fixture_provider_inputs(false));
    end.facts.incomplete_step = Some(IncompleteStep {
        workflow_name: "fixture-steps",
        current_step: Some("verify"),
        exit_condition: None,
        eval_error: None,
    });
    let applied = complete_clean_exit(&fixture, &owners, end).await?;
    assert_eq!(
        applied,
        Some(CleanExit {
            outcome: EndedRunOutcome::Terminated {
                status: RunStatus::Error
            },
            unsettled: false,
        })
    );
    let rows = fixture.rows().await?;
    assert_eq!(rows.run_status, "error");
    assert_eq!(
        rows.run_error.as_deref(),
        Some(
            "Agent session ended before step workflow completed; workflow=fixture-steps; \
             current_step=verify; exit_condition=<none>"
        )
    );
    assert_eq!(owners.completions(), 1);
    assert_eq!(owners.releases(), session_end_set());
    Ok(())
}

/// A clean exit of a run on the hub attests no turns: the caller's own count is replaced by
/// zero, so the run's single tool call is its only activity.
#[tokio::test]
async fn a_clean_exit_on_the_hub_attests_no_turns() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let owners = CleanExitOwners::default();
    let mut end = clean_facts(DeadReasonInputs {
        hub_machine_id: NODE,
        ..fixture_provider_inputs(false)
    });
    end.facts.attested_turns = 9;
    let applied = complete_clean_exit(&fixture, &owners, end).await?;
    assert_eq!(
        applied.map(|exit| exit.outcome),
        Some(EndedRunOutcome::Terminated {
            status: RunStatus::Success
        })
    );
    assert_eq!(
        run_result(&fixture).await?,
        (Some(CLEAN_SUMMARY.to_owned()), 1, 0)
    );
    Ok(())
}

/// Guards: rows the snapshot does not name and an exit that is no longer clean are refused
/// before anything is written, handed off or released. `row.machine_id` stands for the
/// authenticated node, so a foreign machine is the node credential's mismatch.
#[tokio::test]
async fn refused_clean_exits_change_nothing() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let before = fixture.rows().await?;
    let generation = fixture.attempt_generation().await?;
    for (case, row, attempt_generation, dead) in [
        (
            "foreign machine",
            absent(HUB, RUN, TERM),
            generation,
            fixture_provider_inputs(false),
        ),
        (
            "terminal bound to another run",
            absent(NODE, OTHER_RUN, TERM),
            generation,
            fixture_provider_inputs(false),
        ),
        (
            "unknown terminal",
            absent(NODE, RUN, UNKNOWN),
            generation,
            fixture_provider_inputs(false),
        ),
        (
            "unknown run",
            absent(NODE, UNKNOWN, TERM),
            generation,
            fixture_provider_inputs(false),
        ),
        (
            "respawned since the snapshot",
            absent(NODE, RUN, TERM),
            generation + 1,
            fixture_provider_inputs(false),
        ),
        (
            "completion already attempted",
            absent(NODE, RUN, TERM),
            generation,
            fixture_provider_inputs(true),
        ),
        (
            "provider has SessionEnd",
            absent(NODE, RUN, TERM),
            generation,
            died_inputs(),
        ),
    ] {
        let owners = CleanExitOwners::default();
        let applied = apply_clean_exit(
            &fixture.pool,
            &owners,
            sink(),
            &owners,
            row,
            attempt_generation,
            clean_facts(dead),
        )
        .await?;
        assert_eq!(applied, None, "{case}");
        assert_eq!(fixture.rows().await?, before, "{case}");
        assert_eq!(owners.completions(), 0, "{case}");
        assert!(owners.releases().is_empty(), "{case}");
    }
    Ok(())
}

/// Guards: a recorded termination owner, a protected run, a run no longer pending or
/// running, a child no longer bound and a last turn that did not complete are refused
/// before anything is written, handed off or released.
#[tokio::test]
async fn clean_exits_refused_by_the_locked_rows_change_nothing() -> Result<()> {
    for (case, statement) in [
        (
            "termination owner recorded",
            format!(
                "UPDATE agent_runs SET pending_terminal_action = 'complete' WHERE id = '{RUN}'"
            ),
        ),
        (
            "recovery protected",
            format!(
                "UPDATE agent_runs SET resume_metadata_json = '{{\"reconciliation_pending\": true}}'::jsonb \
                 WHERE id = '{RUN}'"
            ),
        ),
        (
            "run already ended",
            format!("UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"),
        ),
        (
            "child no longer bound",
            format!("UPDATE sessions SET agent_run_id = NULL WHERE id = '{CHILD}'"),
        ),
        (
            "last turn interrupted",
            format!(
                "UPDATE attention_states SET payload = jsonb_build_object('turn_lifecycle', \
                 '{{\"generation\": 3, \"turn_state\": \"terminal\", \"disposition\": \"user_interrupted\"}}'::jsonb) \
                 WHERE entry_id = 'session:{CHILD}'"
            ),
        ),
    ] {
        let Some(fixture) = clean_exit_fixture().await? else {
            return Ok(());
        };
        fixture.setup(&statement).await?;
        let before = fixture.rows().await?;
        let owners = CleanExitOwners::default();
        let applied = complete_clean_exit(
            &fixture,
            &owners,
            clean_facts(fixture_provider_inputs(false)),
        )
        .await?;
        assert_eq!(applied, None, "{case}");
        assert_eq!(fixture.rows().await?, before, "{case}");
        assert_eq!(owners.completions(), 0, "{case}");
        assert!(owners.releases().is_empty(), "{case}");
    }
    Ok(())
}

/// A clean exit of a terminal its run moved off is refused: nothing is written, handed off or
/// released, and the terminal stays exited as its absence left it (#27047).
#[tokio::test]
async fn a_clean_exit_of_a_terminal_the_run_moved_off_changes_nothing() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    fixture.move_run_to_other_terminal().await?;
    let before = fixture.rows().await?;
    assert_eq!(before.terminal_state, "exited");
    let owners = CleanExitOwners::default();
    let applied = complete_clean_exit(
        &fixture,
        &owners,
        clean_facts(fixture_provider_inputs(false)),
    )
    .await?;
    assert_eq!(applied, None);
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

/// A termination owner that records its decision between the admission's commit and the
/// settle owns the run: nothing is written, handed off or released, as
/// `complete_agent_run` defers (session_coordinator.py:514-519).
#[tokio::test]
async fn a_termination_owner_between_commit_and_settle_gets_no_write_and_no_release() -> Result<()>
{
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let admitted = admit_fixture_exit(&fixture).await?;
    assert!(admitted.is_some(), "the clean exit is admitted");
    let Some(admission) = admitted else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET pending_terminal_action = 'complete' WHERE id = '{RUN}'"
        ))
        .await?;
    let before = (fixture.rows().await?, run_result(&fixture).await?);
    let owners = CleanExitOwners::default();
    let settled = settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admission).await?;
    assert_eq!(
        settled,
        CleanExit {
            outcome: EndedRunOutcome::OwnedByTerminator,
            unsettled: false,
        }
    );
    assert_eq!((fixture.rows().await?, run_result(&fixture).await?), before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

/// A run that ended between the admission's commit and the settle is left to the owner that
/// settled it: nothing is written, handed off or released. This is the unhealthy sweep's
/// settle with no hook admission (sec-23402-5140-item3-c; lead ruling 57f9feb6), and unlike
/// `complete_agent_run`, which re-notifies and releases an already terminal run
/// (session_coordinator.py:499-506).
#[tokio::test]
async fn a_run_ended_between_commit_and_settle_is_left_to_the_owner_that_settled_it() -> Result<()>
{
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let admitted = admit_fixture_exit(&fixture).await?;
    assert!(admitted.is_some(), "the clean exit is admitted");
    let Some(admission) = admitted else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE agent_runs SET status = 'success', completed_at = NOW() WHERE id = '{RUN}'"
        ))
        .await?;
    let before = (fixture.rows().await?, run_result(&fixture).await?);
    let owners = CleanExitOwners::default();
    let settled = settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admission).await?;
    assert_eq!(
        settled,
        CleanExit {
            outcome: EndedRunOutcome::AlreadyTerminal {
                status: RunStatus::Success
            },
            unsettled: false,
        }
    );
    assert_eq!((fixture.rows().await?, run_result(&fixture).await?), before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

/// Guard: a run whose child session no longer names it by the settle is not the admitted
/// session's run, so the settle's own lock leaves it untouched: nothing is written, handed
/// off or released.
#[tokio::test]
async fn a_run_rebound_to_a_new_session_between_commit_and_settle_is_untouched() -> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let admitted = admit_fixture_exit(&fixture).await?;
    assert!(admitted.is_some(), "the clean exit is admitted");
    let Some(admission) = admitted else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE sessions SET agent_run_id = NULL WHERE id = '{CHILD}'"
        ))
        .await?;
    let before = (fixture.rows().await?, run_result(&fixture).await?);
    let owners = CleanExitOwners::default();
    let settled = settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admission).await?;
    assert_eq!(
        settled,
        CleanExit {
            outcome: EndedRunOutcome::SessionNotBound,
            unsettled: true,
        }
    );
    assert_eq!((fixture.rows().await?, run_result(&fixture).await?), before);
    assert_eq!(owners.completions(), 0);
    assert!(owners.releases().is_empty());
    Ok(())
}

/// Named difference ND1 (lead ruling 014ee83d), kept at Python parity: a run revived under a
/// new terminal attempt with the same child session between the admission's commit and the
/// settle is still settled. Python re-checks only status and `pending_terminal_action`
/// between its check and the settle (agent_health.py:292-299; session_coordinator.py:499,
/// :514-519), never the attempt or the terminal.
#[tokio::test]
async fn a_run_revived_under_a_new_attempt_between_commit_and_settle_settles_as_python_does()
-> Result<()> {
    let Some(fixture) = clean_exit_fixture().await? else {
        return Ok(());
    };
    let admitted = admit_fixture_exit(&fixture).await?;
    assert!(admitted.is_some(), "the clean exit is admitted");
    let Some(admission) = admitted else {
        return Ok(());
    };
    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1, state = 'live' \
             WHERE id = '{TERM}'"
        ))
        .await?;
    let owners = CleanExitOwners::default();
    let settled = settle_clean_exit(&fixture.pool, &owners, sink(), &owners, admission).await?;
    assert_eq!(
        settled,
        CleanExit {
            outcome: EndedRunOutcome::Terminated {
                status: RunStatus::Success
            },
            unsettled: false,
        }
    );
    assert_eq!(fixture.rows().await?.run_status, "success");
    assert_eq!(owners.completions(), 1);
    assert_eq!(owners.releases(), session_end_set());
    Ok(())
}
