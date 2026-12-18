use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::node_commands::{ExitReason, ReportAgent, ReportExit};
use gobby_daemon::nodes::remote_reconcile::{ExitSettlement, ExitTransition, SWEEP_CLEANUP_REASON};
use gobby_daemon::nodes::remote_reconcile_effects::{
    SpawnIdentity, SpawnIdentityError, apply_spawn_identity, apply_sweep_cleanup,
    apply_unlaunched_exit,
};
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::RunDatabase;
use uuid::{Uuid, uuid};

use super::fixture_database::ready_database;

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
const DEPLOYMENT: &str = "node-remote-reconcile-effects-fixture";
const LOCATOR_KEY: &str = "native:reconcile-effects-host:fixture-slot";
const SPAWN_KEY: &str = "native:reconcile-effects-host:spawn-slot";
const SPAWN_LOCATOR: &str = r#"{"host_terminal_id": "spawn-slot"}"#;
const HOST_EPOCH: u64 = 7;
const PID: i32 = 4242;

/// One run of `NODE` with child session `CHILD` and terminal `TERM`, plus an active
/// sibling run `OTHER_RUN` that no effect may touch.
struct Fixture {
    pool: Pool,
    _database: RunDatabase,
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
            pool,
            _database: database,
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
