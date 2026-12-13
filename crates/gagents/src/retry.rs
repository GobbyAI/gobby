//! Retries terminations that did not finish, as `reconcile_pending_terminations` does in
//! `src/gobby/agents/lifecycle_reconciliation.py`.
//!
//! Dormant. The daemon-side caller owns the loop, the terminal lookup, the counts, task
//! recovery and resource cleanup.

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::capture::{EndedRun, RunTerminal, StopFailure};
use crate::runs::completion::CompletionDelivery;
use crate::runs::{RunReadError, TerminalAction};
use crate::termination::SandboxViolations;

/// An active run whose termination was recorded, or whose session ended under a terminal that
/// may still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminationCandidate {
    pub run_id: Uuid,
    pub terminal_id: Option<Uuid>,
    pub child_session_id: Option<Uuid>,
    /// `None` when only its session ended.
    pub action: Option<TerminalAction>,
    pub reason: Option<String>,
    /// The stored tool calls, then turns.
    pub counters: [i32; 2],
}

#[derive(Debug, Clone, Copy)]
pub struct TerminationRetry<'a> {
    pub candidate: &'a TerminationCandidate,
    /// The highest tool calls, then turns, that the run, its session or its transcript holds.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// The machine's candidates, the earliest request first.
pub async fn termination_candidates(
    _pool: &Pool,
    _machine_id: Uuid,
    _limit: i64,
) -> Result<Vec<TerminationCandidate>, RunReadError> {
    Ok(Vec::new())
}

/// Ends one candidate, then hands its completion off once if this call ended it.
pub async fn retry_termination(
    _pool: &Pool,
    _terminal: &dyn RunTerminal,
    _delivery: &dyn CompletionDelivery,
    _sessions: StatusSink,
    _retry: &TerminationRetry<'_>,
) -> Result<EndedRun, StopFailure> {
    Err(StopFailure::NotFound)
}
