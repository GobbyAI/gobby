//! Ends a run at its own agent's request, as `_complete_self_terminated_run` does in
//! `src/gobby/mcp_proxy/tools/agents_termination.py`.
//!
//! Dormant. The daemon-side caller admits the request, stages the handoff, gathers the exit
//! facts and cleans up afterwards.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::capture::{EndedRun, RunTerminal, StopFailure};
use crate::effects::EffectFailure;
use crate::runs::completion::{CompletionDelivery, ExitFacts};
use crate::termination::SandboxViolations;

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
    _pool: &Pool,
    _terminal: Option<&dyn RunTerminal>,
    _delivery: &dyn CompletionDelivery,
    _claims: &dyn ClaimRelease,
    _sessions: StatusSink,
    _request: &StructuredEnd<'_>,
) -> Result<EndedRun, StopFailure> {
    Err(StopFailure::NotFound)
}
