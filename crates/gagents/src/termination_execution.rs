//! What `stop_agent` and `kill_agent` do once [`crate::termination_requests`] admits them,
//! ported from `src/gobby/mcp_proxy/tools/agent_cancellation.py` for a run with a managed
//! terminal on this machine. Dormant: no production caller yet.
//!
//! The daemon caller owns what Python does around this: it refuses the call while the daemon
//! stops, and it cleans up after the run, including its task claim.

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::capture::{EndedRun, RunTerminal, StopFailure};
use crate::messaging::admission::DefinitionSource;
use crate::runs::completion::CompletionDelivery;
use crate::runs::{AgentRunRow, RunStatus};
use crate::termination_requests::AdmittedKill;

/// What ending a run needs from the daemon.
#[derive(Clone, Copy)]
pub struct Execution<'a> {
    pub pool: &'a Pool,
    pub definitions: &'a dyn DefinitionSource,
    pub terminal: &'a dyn RunTerminal,
    pub delivery: &'a dyn CompletionDelivery,
    pub sessions: &'a StatusSink,
    pub machine_id: Uuid,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// A case Python handles and this port does not yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotPorted {
    /// Ending the run means signalling a process that Python looks up.
    ProcessSignal,
    /// A daemon stop parked the run, so a kill asks for its processes to be reaped.
    ParkedRun,
    /// The run is on another machine and is stopped through its node.
    OtherMachine,
    /// A run that ends itself as a success.
    SelfCompletion,
}

/// Why nothing was stopped. The run and its terminal are untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    /// The caller lost the authority the request was admitted with.
    NotOwned,
    /// `stop_agent` takes only a pending or running run.
    NotActive {
        status: RunStatus,
    },
    NotPorted(NotPorted),
}

impl Refusal {
    /// The tool's answer.
    #[must_use]
    pub fn answer(self, run_id: Uuid) -> Value {
        json!({ "stub": run_id })
    }
}

/// A run this call or another writer ended, or the refusal. `Err` is a failure on the way.
pub type Executed = Result<Result<EndedRun, Refusal>, StopFailure>;

/// Cancels the run that [`crate::termination_requests::check_stop`] admitted.
///
/// # Errors
///
/// Returns the [`StopFailure`] that kept the run from being stopped or its ending from being
/// stored. A run that changed since it was admitted is a [`StopFailure::CaptureConflict`].
pub async fn stop_run(
    _execution: Execution<'_>,
    _caller: Option<Uuid>,
    _run: &AgentRunRow,
) -> Executed {
    Err(StopFailure::NotDispatched)
}

/// Cancels or fails the run that [`crate::termination_requests::check_kill`] admitted. A run
/// that already ended with an exited terminal answers its stored ending.
///
/// # Errors
///
/// As [`stop_run`].
pub async fn kill_run(
    _execution: Execution<'_>,
    _caller: Option<Uuid>,
    _kill: &AdmittedKill,
    _debug: bool,
) -> Executed {
    Err(StopFailure::NotDispatched)
}
