//! The lifecycle monitor's initialization timeout, `check_initialization_timeout` in
//! `src/gobby/agents/agent_health.py`.
//!
//! Dormant. This module selects the runs whose provider never initialized and fails the
//! ones whose process left an exited terminal or that have neither a process nor a pending
//! or live terminal. The caller owns every other stop and every cleanup. Nothing may bind
//! the fail until the caller establishes, before it fails a process exit, that the run's
//! process is gone or is not the run's provider (Python's `inspect_agent_process_identity`),
//! and revokes each failed run's credentials after commit, as Python's terminal transition
//! does.

use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

use crate::capture::{EndedRun, RunTerminal, StopFailure};
use crate::runs::{RunReadError, RunStatus};
use crate::termination::{RunEnding, store_ending};

/// How the caller can stop a run that never initialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitExit {
    /// The run's bound terminal is pending or live.
    Terminal(Uuid),
    /// The run has a process and no pending or live terminal; `terminal` is the bound
    /// terminal, if any.
    Process { pid: i32, terminal: Option<Uuid> },
    /// The run has neither a process nor a pending or live terminal.
    Neither,
}

/// A run whose provider never initialized within the timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninitializedRun {
    pub id: Uuid,
    pub exit: InitExit,
    pub error: String,
    /// When the run started, as the caller's process inspection saw it.
    pub started_at: SystemTime,
    /// The child session the caller's process inspection looks for.
    pub child_session: Uuid,
}

/// Returns `machine_id`'s active runs started `init_timeout` or more ago whose child
/// session shows no sign of provider initialization, in start order.
///
/// A run whose resume is in flight (reconciliation pending, or a resume phase of prepared,
/// launch requested or runtime persisted) is left alone however old it is. Python lists
/// only the first 100 active runs before it filters; this selection has no limit.
pub async fn uninitialized_runs(
    pool: &Pool,
    machine_id: Uuid,
    init_timeout: Duration,
) -> Result<Vec<UninitializedRun>, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        let selected = select(tx, machine_id, init_timeout, None).await?;
        Ok(selected.into_iter().map(|(run, _)| run).collect())
    })
    .await
}

/// The selection, each run with whether its bound terminal has exited. `only` narrows it
/// to one run.
async fn select(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    init_timeout: Duration,
    only: Option<Uuid>,
) -> Result<Vec<(UninitializedRun, bool)>, TransactionError> {
    let init_timeout_seconds = init_timeout.as_secs_f64();
    let rows = tx
        .query(
            // Run counters come through Python's live-stat overlay: they count only where
            // the child's counter is NULL.
            "SELECT ar.id, ar.provider, ar.pid, ar.terminal_id,
                    t.state IN ('pending', 'live') AS terminal_active,
                    EXTRACT(EPOCH FROM (now() - ar.started_at))::double precision,
                    ar.started_at, ar.child_session_id,
                    COALESCE(t.state = 'exited', FALSE) AS terminal_exited
             FROM agent_runs ar
             JOIN sessions s ON s.id = ar.child_session_id
             LEFT JOIN terminals t ON t.id = ar.terminal_id
             WHERE ar.status IN ('queued', 'running', 'pending')
               AND ar.machine_id = $1
               AND ($3::uuid IS NULL OR ar.id = $3)
               AND (ar.resume_metadata_json -> 'reconciliation_pending')
                   IS DISTINCT FROM 'true'::jsonb
               AND COALESCE(ar.resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                   NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
               AND now() - ar.started_at >= $2::double precision * interval '1 second'
               AND s.external_id = s.id::text
               AND NOT COALESCE(s.context_injected, FALSE)
               AND COALESCE(s.message_count, 0) <= 0
               AND COALESCE(s.turn_count, ar.turns_used, 0) <= 0
               AND COALESCE(s.tool_call_count, ar.tool_calls_count, 0) <= 0
               AND s.last_activity <= s.created_at
             ORDER BY ar.started_at, ar.id",
            &[&machine_id, &init_timeout_seconds, &only],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let provider: String = row.get(1);
            let pid: Option<i32> = row.get(2);
            let terminal: Option<Uuid> = row.get(3);
            let terminal_active: Option<bool> = row.get(4);
            let age: f64 = row.get(5);
            let exit = match (terminal, terminal_active, pid) {
                (Some(terminal), Some(true), _) => InitExit::Terminal(terminal),
                // Python's `elif run.pid:` reads a pid of zero as no process.
                (_, _, Some(pid)) if pid != 0 => InitExit::Process { pid, terminal },
                _ => InitExit::Neither,
            };
            let run = UninitializedRun {
                id: row.get(0),
                exit,
                // Python formats the age with `.0f`, which rounds.
                error: format!(
                    "Provider connection timed out: agent never initialized after {age:.0}s \
                     (provider={provider})"
                ),
                started_at: row.get(6),
                child_session: row.get(7),
            };
            (run, row.get(8))
        })
        .collect())
}

/// Fails `run`, selected by [`uninitialized_runs`], when its exit is a process with an
/// exited terminal or neither, and returns whether it did.
///
/// Under the run, terminal and child session locks, in Python's order, the run must still
/// be selected with the same exit, start time and child session. A process exit then fails
/// only from running, with an exited terminal and no stored counters, as
/// `fail_uninitialized_with_exited_terminal` in `src/gobby/storage/agents/_lifecycle.py`
/// guards it, and keeps its counters. Neither fails only from pending or running, as
/// `cleanup_agent` in `src/gobby/agents/agent_cleanup.py` does, with the counters its
/// child shows, which are zero. Python matches a snapshot of the child session's
/// timestamps instead of selecting the run again.
pub async fn fail_uninitialized_run(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    init_timeout: Duration,
    run: &UninitializedRun,
    held_terminals: &[Uuid],
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let Some(row) = tx
            .query_opt(
                "SELECT status, terminal_id, child_session_id,
                        COALESCE(tool_calls_count, 0), COALESCE(turns_used, 0)
                 FROM agent_runs WHERE id = $1 FOR UPDATE",
                &[&run.id],
            )
            .await?
        else {
            return Ok(false);
        };
        let status: String = row.get(0);
        let terminal_id: Option<Uuid> = row.get(1);
        let child: Option<Uuid> = row.get(2);
        let stored_counters: [i32; 2] = [row.get(3), row.get(4)];
        if let Some(terminal_id) = terminal_id {
            get_for_update(tx, terminal_id).await?;
        }
        if let Some(child) = child {
            tx.execute("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE", &[&child])
                .await?;
        }
        let selected = select(tx, machine_id, init_timeout, Some(run.id)).await?;
        let Some((current, terminal_exited)) = selected.into_iter().next() else {
            return Ok(false);
        };
        if current.exit != run.exit
            || current.started_at != run.started_at
            || current.child_session != run.child_session
        {
            return Ok(false);
        }
        let counters = match current.exit {
            InitExit::Process {
                terminal: Some(_), ..
            } if status == "running" && terminal_exited && stored_counters == [0, 0] => None,
            InitExit::Neither if matches!(status.as_str(), "pending" | "running") => Some([0, 0]),
            _ => return Ok(false),
        };
        store_ending(
            tx,
            sessions,
            &RunEnding {
                run_id: run.id,
                terminal_id,
                status: RunStatus::Error,
                error: Some(&run.error),
                result: None,
                terminal_reason: None,
                counters,
                sandbox_violations: None,
                held_terminals,
                composed: None,
            },
        )
        .await?;
        Ok(true)
    })
    .await
}

/// Stops a never-initialized run's pending or live terminal and fails the run. Red stub.
pub async fn stop_uninitialized_run(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    sessions: StatusSink,
    machine_id: Uuid,
    init_timeout: Duration,
    run: &UninitializedRun,
    held_terminals: &[Uuid],
) -> Result<Option<EndedRun>, StopFailure> {
    let _ = (
        pool,
        terminal,
        sessions,
        machine_id,
        init_timeout,
        run,
        held_terminals,
    );
    Err(StopFailure::NotFound)
}
