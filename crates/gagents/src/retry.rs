//! Retries terminations that did not finish, as `reconcile_pending_terminations` does in
//! `src/gobby/agents/lifecycle_reconciliation.py`.
//!
//! Dormant. The daemon-side caller owns the loop, the terminal lookup, the counts, task
//! recovery and resource cleanup.

use std::time::SystemTime;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::capture::{EndedRun, RunTerminal, RunTermination, StopFailure, terminate_run};
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{RunReadError, TerminalAction};
use crate::termination::{SandboxViolations, TerminationIntent};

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
                                     OR sessions.agent_run_id = run.id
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
/// the run is no longer the candidate that was selected.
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
    let ended = terminate_run(pool, terminal, sessions, &request).await?;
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
