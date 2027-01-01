//! Retries terminations that did not finish, as `reconcile_pending_terminations` does in
//! `src/gobby/agents/lifecycle_reconciliation.py`.
//!
//! Dormant. The daemon-side caller owns the loop, the terminal lookup, the counts, task
//! recovery and resource cleanup.

use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use uuid::Uuid;

use crate::capture::{
    EndBinding, EndedRun, NoTerminal, RunTerminal, RunTermination, StopFailure,
    TerminalIncarnation, end_bound_run, stop_recorded,
};
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, SandboxViolations, TerminationIntent, bind_intent,
    idle_termination_lock, store_intent, superseded, withdraw_replaced_intent,
};

/// An active run whose termination was recorded, or whose session ended under a terminal that
/// may still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminationCandidate {
    pub run_id: Uuid,
    pub terminal_id: Option<Uuid>,
    pub child_session_id: Option<Uuid>,
    /// The run instance that was selected.
    pub started_at: Option<SystemTime>,
    /// `None` when only its session ended.
    pub action: Option<TerminalAction>,
    pub reason: Option<String>,
    /// The selected intent's request time.
    pub requested_at: Option<SystemTime>,
    /// The stored tool calls, then turns.
    pub counters: [i32; 2],
}

#[derive(Debug, Clone, Copy)]
pub struct TerminationRetry<'a> {
    pub candidate: &'a TerminationCandidate,
    /// The highest tool calls, then turns, that the run, its session or its transcript holds.
    pub counters: [i32; 2],
    /// The closed task's details, appended once to a completed run's result.
    pub close_details: Option<&'a str>,
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// The machine's candidates, the earliest request first.
pub async fn termination_candidates(
    pool: &Pool,
    machine_id: Uuid,
    limit: i64,
) -> Result<Vec<TerminationCandidate>, RunReadError> {
    pool.read_snapshot(async |tx| {
        let rows = tx
            .query(
                "SELECT run.id, run.terminal_id, run.child_session_id,
                        run.pending_terminal_action, run.pending_terminal_reason,
                        COALESCE(run.tool_calls_count, 0), COALESCE(run.turns_used, 0),
                        run.started_at, run.termination_requested_at
                 FROM agent_runs AS run
                 WHERE run.status IN ('pending', 'running')
                   AND run.machine_id = $1
                   AND (
                       run.pending_terminal_action IS NOT NULL
                       OR (
                           EXISTS (
                               SELECT 1 FROM terminals
                               WHERE terminals.id = run.terminal_id
                                 AND terminals.state IN ('pending', 'live')
                           )
                           AND EXISTS (
                               SELECT 1 FROM sessions
                               WHERE sessions.status IN ('expired', 'deleted')
                                 AND (
                                     sessions.id = run.child_session_id
                                     OR (
                                         run.child_session_id IS NULL
                                         AND sessions.agent_run_id = run.id
                                     )
                                 )
                           )
                       )
                   )
                 ORDER BY run.termination_requested_at NULLS LAST, run.updated_at
                 LIMIT $2",
                &[&machine_id, &limit],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| TerminationCandidate {
                run_id: row.get(0),
                terminal_id: row.get(1),
                child_session_id: row.get(2),
                started_at: row.get(7),
                action: row.get::<_, Option<&str>>(3).and_then(pending_action),
                reason: row.get(4),
                requested_at: row.get(8),
                counters: [row.get(5), row.get(6)],
            })
            .collect())
    })
    .await
}

/// The table admits only these four.
fn pending_action(text: &str) -> Option<TerminalAction> {
    match text {
        "complete" => Some(TerminalAction::Complete),
        "fail" => Some(TerminalAction::Fail),
        "timeout" => Some(TerminalAction::Timeout),
        "cancel" => Some(TerminalAction::Cancel),
        _ => None,
    }
}

/// Ends one candidate, then hands its completion off once if this call ended it. `None` when
/// the run is no longer the candidate that was selected, which leaves its intent in place, or
/// when [`withdraw_replaced_intent`] cleared the intent.
/// `terminal` must be the candidate's terminal. Every host call and the ending are bound to the
/// terminal attempt read under admission's lock, and a run with no terminal makes no call; a
/// host or a terminal row holding another attempt ends nothing and also returns `None`.
pub async fn retry_termination(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    retry: &TerminationRetry<'_>,
) -> Result<Option<EndedRun>, StopFailure> {
    let run_id = retry.candidate.run_id;
    let action = retry
        .candidate
        .action
        .unwrap_or(if retry.counters == [0, 0] {
            TerminalAction::Fail
        } else {
            TerminalAction::Complete
        });
    let recorded = retry
        .candidate
        .reason
        .as_deref()
        .filter(|reason| !reason.is_empty());
    let (default_reason, verb) = match action {
        TerminalAction::Complete => (None, "completed"),
        TerminalAction::Fail => (
            Some("Agent completed with no activity (0 tool calls, 0 turns)"),
            "failed",
        ),
        TerminalAction::Timeout => (None, "failed"),
        TerminalAction::Cancel => (Some("user_cancelled"), "cancelled"),
    };
    let request = RunTermination {
        intent: TerminationIntent {
            run_id,
            action,
            reason: recorded.or(default_reason),
            result_prefix: None,
        },
        terminal_reason: None,
        close_details: retry.close_details,
        counters: retry.counters,
        sandbox_violations: retry.sandbox_violations,
        held_terminals: retry.held_terminals,
    };
    let candidate = retry.candidate;
    let admission = pool
        .fenced_transaction(None, async |tx| admit(tx, candidate, &request.intent).await)
        .await
        .map_err(StopFailure::Storage)?;
    let (state, requested_at, incarnation) = match admission {
        None => return Ok(None),
        Some(Admission::Recorded(state, requested_at, incarnation)) => {
            (state, requested_at, incarnation)
        }
        Some(Admission::Refused(status)) => return Err(StopFailure::NotActive { status }),
        Some(Admission::NotFound) => return Err(StopFailure::NotFound),
    };
    // A moved child leaves a recorded intent with its run; only a candidate selected for its
    // ended session is bound to that session, or to having none.
    let admitted = Admitted {
        terminal_id: candidate.terminal_id,
        started_at: candidate.started_at,
        child_session: candidate
            .action
            .is_none()
            .then_some(candidate.child_session_id),
        // An identical rewrite of the intent (the same action and reason) keeps the first
        // request time, as Python's COALESCE does, so it is the same intent and binds.
        requested_at: Some(requested_at),
        terminal_attempt: None,
    };
    // A run with no terminal has no attempt to bind, so no call reaches the host.
    let terminal: &dyn RunTerminal = if incarnation.is_some() {
        terminal
    } else {
        &NoTerminal
    };
    let stopped = match stop_recorded(
        pool,
        terminal,
        &request.intent,
        state,
        Some(&admitted),
        incarnation.as_ref(),
    )
    .await
    {
        Err(StopFailure::OtherAttempt) => return Ok(None),
        Err(StopFailure::CaptureConflict) => {
            return if superseded(pool, run_id, &admitted)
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
    let (ended, _) = end_bound_run(
        pool,
        sessions,
        &request,
        &stopped,
        None,
        Some(&admitted),
        incarnation
            .as_ref()
            .map_or(EndBinding::Run, EndBinding::Terminal),
    )
    .await?;
    // Another instance holds the run or its terminal, and the next pass may select it again.
    if !ended.ended_here && matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Ok(None);
    }
    if ended.ended_here {
        // The run is already ended, so a refusal while the daemon stops changes nothing here.
        let _ = delivery
            .deliver_completion(CompletionHandoff::Existing {
                run_id,
                message: Some(format!("Agent {run_id} {verb}")),
            })
            .await;
    }
    Ok(Some(ended))
}

/// What [`admit`] found for a run that is still the candidate, or that is no longer active.
enum Admission {
    /// The intent stands, with its capture state, request time and the terminal attempt
    /// locked with it.
    Recorded(
        CaptureState,
        Option<SystemTime>,
        Option<TerminalIncarnation>,
    ),
    /// The run is not pending or running, so nothing changed.
    Refused(RunStatus),
    NotFound,
}

/// Records the intent under the run, terminal and session locks while the run is still the
/// candidate: the same terminal, start time, stored intent and request time, and for a
/// candidate selected for its ended session, the same child, a terminal that may still run
/// and a session that still ended. That session is the child, or with no child, one linked
/// to the run. `None` when it is not, when the terminal is not proven to be the run's own on
/// its machine, or when its intent was for a replaced attempt, which withdraws the intent.
/// A run that is gone or no longer active is reported as the intent write finds it.
async fn admit(
    tx: &Transaction<'_>,
    candidate: &TerminationCandidate,
    intent: &TerminationIntent<'_>,
) -> Result<Option<Admission>, RunReadError> {
    let idle_owned: bool = tx
        .query_one(
            "SELECT NOT pg_try_advisory_xact_lock(hashtext($1))",
            &[&idle_termination_lock(candidate.run_id)],
        )
        .await?
        .get(0);
    if idle_owned {
        return Ok(None);
    }
    let Some(row) = tx
        .query_opt(
            "SELECT status IN ('pending', 'running'), terminal_id, child_session_id,
                    pending_terminal_action, pending_terminal_reason,
                    result, capture_id, capture_revision, started_at, termination_requested_at,
                    machine_id
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&candidate.run_id],
        )
        .await?
    else {
        return Ok(Some(Admission::NotFound));
    };
    if !row.get::<_, bool>(0) {
        return record(tx, intent, None).await.map(Some);
    }
    let terminal_id: Option<Uuid> = row.get(1);
    let child: Option<Uuid> = row.get(2);
    let mut locked = None;
    if let Some(terminal_id) = terminal_id {
        locked = get_for_update(tx, terminal_id).await?;
    }
    if locked.as_ref().is_some_and(|terminal| {
        terminal.machine_id != row.get::<_, Uuid>(10)
            || terminal.agent_run_id != Some(candidate.run_id)
    }) {
        return Ok(None);
    }
    let terminal_runs = locked
        .as_ref()
        .is_some_and(|terminal| matches!(terminal.state, State::Pending | State::Live));
    let incarnation = locked.as_ref().map(TerminalIncarnation::from);
    let mut child_ended = false;
    if let Some(child) = child {
        child_ended = tx
            .query_opt(
                "SELECT COALESCE(status IN ('expired', 'deleted'), false)
                 FROM sessions WHERE id = $1 FOR UPDATE",
                &[&child],
            )
            .await?
            .is_some_and(|row| row.get(0));
    }
    let action: Option<&str> = row.get(3);
    let reason: Option<&str> = row.get(4);
    let started_at: Option<SystemTime> = row.get(8);
    let requested_at: Option<SystemTime> = row.get(9);
    if terminal_id != candidate.terminal_id
        || started_at != candidate.started_at
        || action != candidate.action.map(TerminalAction::as_str)
        || reason != candidate.reason.as_deref()
        || requested_at != candidate.requested_at
        || withdraw_replaced_intent(tx, candidate.run_id).await?
    {
        return Ok(None);
    }
    if candidate.action.is_none() {
        if child != candidate.child_session_id || !terminal_runs {
            return Ok(None);
        }
        // A session linked to the run counts only while the run has no child: a moved child
        // leaves its old session linked.
        let ended = child_ended
            || (child.is_none()
                && !tx
                    .query(
                        "SELECT 1 FROM sessions
                         WHERE agent_run_id = $1 AND status IN ('expired', 'deleted')
                         FOR UPDATE",
                        &[&candidate.run_id],
                    )
                    .await?
                    .is_empty());
        if !ended {
            return Ok(None);
        }
    }
    // The same intent again keeps its request time, as Python's writer does.
    if action == Some(intent.action.as_str()) && reason == intent.reason {
        let state = CaptureState {
            result: row.get(5),
            capture_id: row.get(6),
            capture_revision: row.get(7),
        };
        // What the intent did not name yet is now this attempt's, for every later pass.
        bind_intent(tx, candidate.run_id).await?;
        return Ok(Some(Admission::Recorded(state, requested_at, incarnation)));
    }
    record(tx, intent, incarnation).await.map(Some)
}

/// Writes the intent for the locked attempt, with the request time it stamped.
async fn record(
    tx: &Transaction<'_>,
    intent: &TerminationIntent<'_>,
    incarnation: Option<TerminalIncarnation>,
) -> Result<Admission, RunReadError> {
    Ok(match store_intent(tx, intent).await? {
        IntentOutcome::Recorded(state) => {
            let requested_at = bind_intent(tx, intent.run_id).await?;
            Admission::Recorded(state, requested_at, incarnation)
        }
        IntentOutcome::NotActive { status } => Admission::Refused(status),
        IntentOutcome::NotFound => Admission::NotFound,
    })
}
