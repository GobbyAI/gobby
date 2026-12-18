//! `end_agent_run`: an agent ends its own run, ported from
//! `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py` and `_complete_self_terminated_run`
//! in `src/gobby/mcp_proxy/tools/agents_termination.py`, for a run with a managed terminal on
//! this machine. Dormant: no production caller yet.
//!
//! The daemon caller owns what Python does around this: it gathers the exit facts and counters,
//! cleans up after the run and registers the tool.

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::capture::RunTerminal;
use crate::runs::completion::{CompletionDelivery, ExitFacts};
use crate::structured_end::ClaimRelease;
use crate::termination::SandboxViolations;

/// What ending the caller's run needs from the daemon.
#[derive(Clone, Copy)]
pub struct SelfEnd<'a> {
    pub pool: &'a Pool,
    pub terminal: &'a dyn RunTerminal,
    pub delivery: &'a dyn CompletionDelivery,
    pub claims: &'a dyn ClaimRelease,
    pub sessions: &'a StatusSink,
    pub machine_id: Uuid,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// Who is calling, as the request context names it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Caller {
    /// The run the server trusts the request to come from.
    pub run_id: Option<Uuid>,
    /// The calling session.
    pub session_id: Option<Uuid>,
}

/// What the daemon gathered about the run's exit.
pub struct EndFacts<'a> {
    pub exit: ExitFacts<'a>,
    /// The closed task's details, appended once to the run's result.
    pub close_details: Option<&'a str>,
    /// Tool calls, then turns.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
}

/// Ends the caller's own run with the handoff in `arguments` and answers as the tool does.
pub async fn end_agent_run(
    execution: SelfEnd<'_>,
    caller: Caller,
    arguments: &Map<String, Value>,
    facts: &EndFacts<'_>,
) -> Value {
    let _ = (execution, caller, arguments, facts);
    json!({"success": false, "error": "not implemented", "error_code": "not_implemented"})
}
