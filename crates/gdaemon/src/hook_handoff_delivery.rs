//! Dormant delegation of an eligible AfterTool handoff to the terminal owner.

use gobby_terminals::{
    family::{RouteLatch, SupervisorMode},
    write_api::Route,
};
use uuid::Uuid;

/// The session and attempt from a classified, eligible completion.
#[derive(Debug, PartialEq, Eq)]
pub struct HandoffDeliveryRequest<'a> {
    pub session_id: Uuid,
    pub attempt_id: &'a str,
}

/// Request delivery for the admitted session when the terminal owner is available.
pub fn delegate_after_tool_handoff<'a>(
    terminals: &RouteLatch,
    route: Option<&Route>,
    admitted_session: Uuid,
    completion: Option<HandoffDeliveryRequest<'a>>,
    claim_and_schedule: impl FnOnce(&Route, HandoffDeliveryRequest<'a>),
) {
    if let (SupervisorMode::Owner, Some(route), Some(completion)) =
        (terminals.mode(), route, completion)
        && completion.session_id == admitted_session
    {
        claim_and_schedule(route, completion);
    }
}

pub mod boundary;
pub mod command;
pub mod watch;

/// One native owner shared by staged delivery, boundary notification and Codex watch.
pub struct Owner {
    pub boundary: boundary::BoundaryRegistry,
}

impl Owner {
    /// The compiled terminal mode selects the owner for all handoff effects.
    pub fn bind(_terminals: &RouteLatch) -> Option<Self> {
        None
    }
}

#[cfg(test)]
#[path = "hook_handoff_delivery/owner_tests.rs"]
mod tests;
