//! Dormant delegation of an eligible AfterTool handoff to the terminal owner.

use std::sync::Arc;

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

pub mod agy;
pub mod boundary;
pub mod command;
mod owner;
mod production;
pub mod watch;
pub use owner::{CodexReadiness, ContinuationTarget, StagedDelivery};
pub(crate) use production::ProductionHandoff;

/// One native owner shared by staged delivery, boundary notification and Codex watch.
pub struct Owner {
    pub boundary: Arc<boundary::BoundaryRegistry>,
    dispatch_owner: Uuid,
    jobs: tokio::sync::Mutex<tokio::task::JoinSet<()>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Owner {
    /// The compiled terminal mode selects the owner for all handoff effects.
    pub fn bind(terminals: &RouteLatch) -> Option<Self> {
        (terminals.mode() == SupervisorMode::Owner).then(|| Self {
            boundary: Arc::new(boundary::BoundaryRegistry::default()),
            dispatch_owner: Uuid::new_v4(),
            jobs: tokio::sync::Mutex::new(tokio::task::JoinSet::new()),
            shutdown: tokio::sync::watch::channel(false).0,
        })
    }
}

#[cfg(test)]
#[path = "hook_handoff_delivery/owner_tests.rs"]
mod tests;
