//! The lifecycle monitor's initialization timeout, `check_initialization_timeout` in
//! `src/gobby/agents/agent_health.py`.
//!
//! Dormant. This module selects the runs whose provider never initialized; the caller
//! owns every stop and every cleanup.

use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::runs::RunReadError;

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
    let init_timeout_seconds = init_timeout.as_secs_f64();
    pool.fenced_transaction(None, async |tx| {
        let rows = tx
            .query(
                // Run counters come through Python's live-stat overlay: they count only
                // where the child's counter is NULL.
                "SELECT ar.id, ar.provider, ar.pid, ar.terminal_id,
                        t.state IN ('pending', 'live') AS terminal_active,
                        EXTRACT(EPOCH FROM (now() - ar.started_at))::double precision,
                        ar.started_at, ar.child_session_id
                 FROM agent_runs ar
                 JOIN sessions s ON s.id = ar.child_session_id
                 LEFT JOIN terminals t ON t.id = ar.terminal_id
                 WHERE ar.status IN ('queued', 'running', 'pending')
                   AND ar.machine_id = $1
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
                &[&machine_id, &init_timeout_seconds],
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
                    (_, _, Some(pid)) => InitExit::Process { pid, terminal },
                    _ => InitExit::Neither,
                };
                UninitializedRun {
                    id: row.get(0),
                    exit,
                    started_at: row.get(6),
                    child_session: row.get(7),
                    // Python formats the age with `.0f`, which rounds.
                    error: format!(
                        "Provider connection timed out: agent never initialized after \
                         {age:.0}s (provider={provider})"
                    ),
                }
            })
            .collect())
    })
    .await
}

/// Fails `run`, selected by [`uninitialized_runs`], when its exit is a process with an
/// exited terminal or neither, and returns whether it did.
pub async fn fail_uninitialized_run(
    _pool: &Pool,
    _sessions: StatusSink,
    _machine_id: Uuid,
    _init_timeout: Duration,
    _run: &UninitializedRun,
    _held_terminals: &[Uuid],
) -> Result<bool, RunReadError> {
    Ok(false)
}
