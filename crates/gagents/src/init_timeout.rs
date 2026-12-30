//! The lifecycle monitor's initialization timeout, `check_initialization_timeout` in
//! `src/gobby/agents/agent_health.py`.
//!
//! Dormant. This module selects the runs whose provider never initialized, stops the
//! pending or live terminal of each that has one, and fails the ones whose process left an
//! exited terminal or that have neither a process nor a pending or live terminal. The
//! caller owns the process stop and every cleanup. Nothing may bind the stop or the fail
//! until the caller establishes, before it fails a process exit, that the run's process is
//! gone or is not the run's provider (Python's `inspect_agent_process_identity`), and hands
//! each run stopped or failed here to the daemon's completion deliverer after commit, which
//! also revokes the run's credentials, as Python's terminal transition does. Nor may anything
//! bind them until the terminal capture and stop are bound to the admitted run instance, and
//! until every writer that overwrites a terminal intent stamps a request time later than the
//! one it replaces (see [`stop_uninitialized_run`]).

use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

use crate::capture::{
    EndedRun, RunTerminal, RunTermination, StopFailure, TerminalIncarnation, end_admitted_run,
    stop_recorded,
};
use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, IntentOutcome, RunEnding, TerminationIntent, store_ending, store_intent, superseded,
};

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
    /// The provider the caller's process inspection looks for.
    pub provider: String,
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
                provider,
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
        let Some(locked) = requalify(tx, machine_id, init_timeout, run).await? else {
            return Ok(false);
        };
        let counters = match run.exit {
            InitExit::Process {
                terminal: Some(_), ..
            } if locked.status == "running"
                && locked.terminal_exited
                && locked.stored_counters == [0, 0] =>
            {
                None
            }
            InitExit::Neither if matches!(locked.status.as_str(), "pending" | "running") => {
                Some([0, 0])
            }
            _ => return Ok(false),
        };
        store_ending(
            tx,
            sessions,
            &RunEnding {
                run_id: run.id,
                terminal_id: locked.terminal_id,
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

/// Stores the fail intent of `run`, selected by [`uninitialized_runs`], when its exit is a
/// process without a terminal, and returns whether it did. It signals nothing and ends
/// nothing: the unhealthy-run sweep stops the process and then ends the run.
///
/// Under the locks of [`fail_uninitialized_run`] the run must still be selected the same way.
/// An intent it already holds stays as it is.
pub async fn record_uninitialized_process(
    pool: &Pool,
    machine_id: Uuid,
    init_timeout: Duration,
    run: &UninitializedRun,
) -> Result<bool, RunReadError> {
    if !matches!(run.exit, InitExit::Process { terminal: None, .. }) {
        return Ok(false);
    }
    pool.fenced_transaction(None, async |tx| {
        match requalify(tx, machine_id, init_timeout, run).await? {
            Some(locked) if !locked.intent_pending => {}
            _ => return Ok(false),
        }
        let intent = TerminationIntent {
            run_id: run.id,
            action: TerminalAction::Fail,
            reason: Some(&run.error),
            result_prefix: None,
        };
        let outcome = store_intent(tx, &intent).await?;
        Ok(matches!(outcome, IntentOutcome::Recorded(_)))
    })
    .await
}

/// Stops the pending or live terminal of `run`, selected by [`uninitialized_runs`], and
/// fails the run with its timeout error, as `_terminate_terminal_run` in
/// `src/gobby/agents/agent_health.py` does. `None` means the run was not stopped: its exit
/// is not a terminal, it is no longer selected the same way, it already holds a terminal
/// intent, it became another instance before its terminal was stopped, or the host holds
/// another attempt of the terminal, which releases the intent stored here.
///
/// The fail intent is stored in the transaction that holds the run, terminal and child
/// session locks and selects the run again with the same exit, start time and child
/// session. Python stops on its selection snapshot. A run that already holds any part of
/// a terminal intent is refused there and its intent is left as it is, where Python
/// overwrites the action and reason. The intent stored here therefore carries this
/// transaction's own request time. The capture and the ending that follow are bound to
/// that admitted instance (start time, child session, terminal): a capture for another
/// instance is not stored and nothing is stopped; an ending for another instance is not
/// made, and the run's stored status comes back with `ended_here` false. Either way the
/// intent is cleared only while its action, reason and request time are still the ones
/// stored here. A capture refused while the run is still the admitted instance is
/// [`StopFailure::CaptureConflict`] and keeps the intent. Counters are zero, as the child
/// shows them. `terminal` must be the host's handle for the terminal named in `run.exit`.
///
/// Every host call is bound to the terminal attempt read under the terminal row's lock,
/// and a stop that stores no capture checks the admitted instance once more before it.
/// Binding this to a live caller still needs two things. No SQL guard covers the host
/// capture or stop, so the run can become another instance between the last check and the
/// host stop; closing that needs a lifecycle exclusion held across them. And the request
/// time identifies this intent only while every writer that
/// overwrites an intent stamps a later request time. This crate's
/// [`record_termination_intent`](crate::termination::record_termination_intent) does;
/// Python's `record_termination_intent` keeps the first time, so it must not write runs
/// this clears.
pub async fn stop_uninitialized_run(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    sessions: StatusSink,
    machine_id: Uuid,
    init_timeout: Duration,
    run: &UninitializedRun,
    held_terminals: &[Uuid],
) -> Result<Option<EndedRun>, StopFailure> {
    let InitExit::Terminal(terminal_id) = run.exit else {
        return Ok(None);
    };
    let admitted = Admitted {
        terminal_id: Some(terminal_id),
        started_at: Some(run.started_at),
        child_session: Some(Some(run.child_session)),
        requested_at: None,
    };
    let intent = TerminationIntent {
        run_id: run.id,
        action: TerminalAction::Fail,
        reason: Some(&run.error),
        result_prefix: None,
    };
    let admission = pool
        .fenced_transaction(None, async |tx| {
            let incarnation = match requalify(tx, machine_id, init_timeout, run).await? {
                Some(locked) if !locked.intent_pending => locked.incarnation,
                _ => return Ok(None),
            };
            let outcome = store_intent(tx, &intent).await?;
            let requested_at: Option<SystemTime> = tx
                .query_one(
                    "SELECT termination_requested_at FROM agent_runs WHERE id = $1",
                    &[&run.id],
                )
                .await?
                .get(0);
            Ok::<_, RunReadError>(Some((outcome, requested_at, incarnation)))
        })
        .await
        .map_err(StopFailure::Storage)?;
    let (state, requested_at, incarnation) = match admission {
        None => return Ok(None),
        Some((IntentOutcome::Recorded(state), Some(requested_at), incarnation)) => {
            (state, requested_at, incarnation)
        }
        Some((IntentOutcome::NotActive { status }, ..)) => {
            return Err(StopFailure::NotActive { status });
        }
        Some((IntentOutcome::Recorded(_) | IntentOutcome::NotFound, ..)) => {
            return Err(StopFailure::NotFound);
        }
    };
    let release =
        |superseded_only| release_intent(pool, run, &admitted, requested_at, superseded_only);
    let bound = incarnation.as_ref();
    let stopped = match stop_recorded(pool, terminal, &intent, state, Some(&admitted), bound).await
    {
        // The host holds a newer attempt of the terminal, which this intent does not own.
        Err(StopFailure::OtherAttempt) => {
            release(false).await.map_err(StopFailure::Storage)?;
            return Ok(None);
        }
        Err(StopFailure::CaptureConflict) => {
            return if release(true).await.map_err(StopFailure::Storage)?
                || superseded(pool, run.id, &admitted)
                    .await
                    .map_err(StopFailure::Storage)?
            {
                Ok(None)
            } else {
                Err(StopFailure::CaptureConflict)
            };
        }
        stopped => stopped?,
    };
    let request = RunTermination {
        intent,
        terminal_reason: None,
        close_details: None,
        counters: [0, 0],
        sandbox_violations: None,
        held_terminals,
    };
    let (ended, _) =
        end_admitted_run(pool, sessions, &request, &stopped, None, Some(&admitted)).await?;
    if !ended.ended_here && matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        release(true).await.map_err(StopFailure::Ending)?;
    }
    Ok(Some(ended))
}

/// Clears the fail intent this driver stored, and returns whether it did. With
/// `superseded_only` it clears only once the run is another instance; without it, as when
/// the host holds another attempt of the terminal, the unchanged run's intent clears too.
/// The action, reason and request time must still be the ones stored, so an intent another
/// writer stored or rewrote stays. An identical rewrite (the same action and reason) keeps
/// the first request time, as Python's COALESCE does, so it is the same intent and clears.
async fn release_intent(
    pool: &Pool,
    run: &UninitializedRun,
    admitted: &Admitted,
    requested_at: SystemTime,
    superseded_only: bool,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let released = tx
            .execute(
                "UPDATE agent_runs
                 SET pending_terminal_action = NULL,
                     pending_terminal_reason = NULL,
                     termination_requested_at = NULL,
                     updated_at = statement_timestamp()
                 WHERE id = $1
                   AND status IN ('pending', 'running')
                   AND pending_terminal_action = 'fail'
                   AND pending_terminal_reason = $2
                   AND termination_requested_at = $3
                   AND (NOT $7
                        OR started_at IS DISTINCT FROM $4
                        OR child_session_id IS DISTINCT FROM $5
                        OR terminal_id IS DISTINCT FROM $6)",
                &[
                    &run.id,
                    &run.error,
                    &requested_at,
                    &admitted.started_at,
                    &admitted.child_session,
                    &admitted.terminal_id,
                    &superseded_only,
                ],
            )
            .await?;
        Ok::<_, RunReadError>(released == 1)
    })
    .await
}

/// What the run's locked row holds once it is selected again.
struct Locked {
    status: String,
    terminal_id: Option<Uuid>,
    stored_counters: [i32; 2],
    terminal_exited: bool,
    /// Whether any part of a terminal intent is stored.
    intent_pending: bool,
    /// The terminal attempt read under the terminal row's lock.
    incarnation: Option<TerminalIncarnation>,
}

/// Locks the run, its terminal and its child session, in Python's order, then selects the
/// run again. `None` unless it is still selected with the same exit, start time and child
/// session.
async fn requalify(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    init_timeout: Duration,
    run: &UninitializedRun,
) -> Result<Option<Locked>, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, child_session_id,
                    COALESCE(tool_calls_count, 0), COALESCE(turns_used, 0),
                    pending_terminal_action IS NOT NULL
                        OR pending_terminal_reason IS NOT NULL
                        OR termination_requested_at IS NOT NULL
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await?
    else {
        return Ok(None);
    };
    let terminal_id: Option<Uuid> = row.get(1);
    let child: Option<Uuid> = row.get(2);
    let mut incarnation = None;
    if let Some(terminal_id) = terminal_id {
        incarnation = get_for_update(tx, terminal_id)
            .await?
            .as_ref()
            .map(TerminalIncarnation::from);
    }
    if let Some(child) = child {
        tx.execute("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE", &[&child])
            .await?;
    }
    let selected = select(tx, machine_id, init_timeout, Some(run.id)).await?;
    let Some((current, terminal_exited)) = selected.into_iter().next() else {
        return Ok(None);
    };
    if current.exit != run.exit
        || current.started_at != run.started_at
        || current.child_session != run.child_session
    {
        return Ok(None);
    }
    Ok(Some(Locked {
        status: row.get(0),
        terminal_id,
        stored_counters: [row.get(3), row.get(4)],
        terminal_exited,
        intent_pending: row.get(5),
        incarnation,
    }))
}
