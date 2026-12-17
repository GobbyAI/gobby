use gobby_core::route_family::BoxFut;
use gobby_ingress::handlers::session_end::SessionEndStatus;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use uuid::Uuid;

use super::unavailable;

/// Facts from the admitted session row and terminal/managed ingress gates.
pub struct SessionEndBinding {
    pub session_id: Uuid,
    pub source: SessionSource,
    pub session_type: String,
    pub previous_status: Option<String>,
    pub native_child: bool,
    pub live_cli: bool,
    pub hub_local: bool,
    pub spawned: bool,
    pub has_admitted_run: bool,
}

/// Terminal ownership read for the bound session only.
#[derive(Clone, Copy)]
pub struct SessionEndTerminal {
    pub id: Uuid,
    pub owned_by_gobby: bool,
    pub has_agent_run: bool,
}

/// Ordered effects on the binding held by this delivery's owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndStep<'a> {
    MarkRecentlyHandled,
    CancelSpawnedClear,
    ResetOperatorIdentity,
    SettleGracefulOwner,
    EnqueueAutoLink { cwd: Option<&'a str> },
    CompleteAdmittedRun { attested_turns: Option<u32> },
    UnbindEpicWorkspace,
    DeleteStepInstances,
    ReleasePlanningLocks,
    WriteStatus(SessionEndStatus),
    ReleaseTerminal { terminal_id: Uuid },
    MarkTerminalExited { terminal_id: Uuid },
}

pub trait SessionEndPorts: Sync {
    /// The authenticated binding is supplied by ingress, without a payload lookup.
    fn binding(&self) -> Option<&SessionEndBinding>;
    fn apply<'a>(&'a self, step: SessionEndStep<'a>) -> BoxFut<'a, Result<(), HandlerError>>;
    fn attested_turns(&self) -> BoxFut<'_, Result<u32, HandlerError>>;
    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError>;
    fn live_terminal(&self) -> BoxFut<'_, Result<Option<SessionEndTerminal>, HandlerError>>;
}

pub async fn session_end(
    _event: &mut HookEvent,
    _ports: &impl SessionEndPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::SessionEnd))
}

#[cfg(test)]
#[path = "session_end/tests.rs"]
mod tests;
