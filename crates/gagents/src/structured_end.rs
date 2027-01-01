//! Ends a run at its own agent's request, as `_complete_self_terminated_run` does in
//! `src/gobby/mcp_proxy/tools/agents_termination.py`.
//!
//! Dormant. The daemon-side caller admits the request, stages the handoff, gathers the exit
//! facts and cleans up afterwards.
//!
//! The stop runs outside the write fence. The claim release is its own fenced write after the
//! ending commits, so a fence lost between them leaves the run ended and the claim held.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::capture::{
    EndedRun, RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal, StoredEnding,
    end_stopped_run, stop_and_end_run,
};
use crate::effects::EffectFailure;
use crate::runs::completion::{
    CompletionDelivery, CompletionHandoff, ComposedResult, ExitFacts, compose_exit,
};
use crate::runs::{RunStatus, TerminalAction};
use crate::termination::{SandboxViolations, TerminationIntent, stored_text};

/// The task store's claim release.
pub trait ClaimRelease: Send + Sync {
    /// Clears the task's claim in its own fenced transaction, and only while `owner` holds it.
    fn release_claim(&self, task_id: Uuid, owner: Uuid) -> BoxFut<'_, Result<(), EffectFailure>>;
}

#[derive(Debug, Clone, Copy)]
pub struct StructuredEnd<'a> {
    pub run_id: Uuid,
    pub exit: ExitFacts<'a>,
    /// The closed task's details, appended once to the run's result.
    pub close_details: Option<&'a str>,
    /// Tool calls, then turns.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// Ends the run, releases its task's claim after a clean success, then hands its completion
/// off once. Without a terminal nothing is captured or stopped.
pub async fn end_structured_run(
    pool: &Pool,
    terminal: Option<&dyn RunTerminal>,
    delivery: &dyn CompletionDelivery,
    claims: &dyn ClaimRelease,
    sessions: StatusSink,
    request: &StructuredEnd<'_>,
) -> Result<EndedRun, StopFailure> {
    let run_id = request.run_id;
    let (result, message) = compose_exit(run_id, &request.exit);
    let termination = RunTermination {
        intent: TerminationIntent {
            run_id,
            action: TerminalAction::Complete,
            reason: None,
            result_prefix: None,
        },
        terminal_reason: result.terminal_reason.as_deref(),
        close_details: request.close_details,
        counters: request.counters,
        sandbox_violations: request.sandbox_violations,
        held_terminals: request.held_terminals,
    };
    let (ended, stored) = match terminal {
        Some(terminal) => {
            stop_and_end_run(pool, terminal, sessions, &termination, Some(&result)).await?
        }
        None => {
            let absent = StoppedTerminal {
                effect: StopEffect::AlreadyAbsent,
                captured: None,
            };
            end_stopped_run(pool, sessions, &termination, &absent, Some(&result)).await?
        }
    };
    if ended.status == RunStatus::Queued {
        return Err(StopFailure::NotActive {
            status: ended.status,
        });
    }
    settle(claims, delivery, run_id, ended, stored, result, message).await;
    Ok(ended)
}

/// Releases the ended run's task claim after a clean success, then hands its completion off
/// once, with the stored status and error when it did not end in success.
pub(crate) async fn settle(
    claims: &dyn ClaimRelease,
    delivery: &dyn CompletionDelivery,
    run_id: Uuid,
    ended: EndedRun,
    stored: StoredEnding,
    mut result: ComposedResult,
    message: String,
) {
    if ended.status != RunStatus::Success {
        stored_text(ended.status).clone_into(&mut result.status);
        result.error = stored.error;
    } else if stored.terminal_reason.is_none()
        && result.status == "success"
        && let (Some(task_id), Some(owner)) = (stored.task_id, stored.child_session_id)
    {
        // The claim settles before the waiters wake. They still hear of the ended run when the
        // release fails.
        let _ = claims.release_claim(task_id, owner).await;
    }
    // The run is already ended, so a refusal while the daemon stops changes nothing here.
    let _ = delivery
        .deliver_completion(CompletionHandoff::Composed {
            run_id,
            result: Some(result),
            message,
        })
        .await;
}
