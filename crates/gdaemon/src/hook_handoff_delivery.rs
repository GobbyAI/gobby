//! Dormant delegation of an eligible AfterTool handoff to the terminal owner.

use gobby_terminals::{family::RouteLatch, write_api::Route};
use uuid::Uuid;

/// The session and attempt from a classified, eligible completion.
#[derive(Debug, PartialEq, Eq)]
pub struct HandoffDeliveryRequest<'a> {
    pub session_id: Uuid,
    pub attempt_id: &'a str,
}

pub fn delegate_after_tool_handoff<'a>(
    _terminals: &RouteLatch,
    _route: Option<&Route>,
    _admitted_session: Uuid,
    _completion: Option<HandoffDeliveryRequest<'a>>,
    _claim_and_schedule: impl FnOnce(&Route, HandoffDeliveryRequest<'a>),
) {
}
