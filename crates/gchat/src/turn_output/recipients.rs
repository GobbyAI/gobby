use std::sync::Arc;

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSender};
use serde_json::Value;

use crate::ws_heartbeat::{ChatState, caller_permits};
use crate::ws_turn::TurnIdentity;

pub(super) fn recipients<'a>(
    state: Option<&'a ChatState>,
    target: &'a TurnIdentity,
    token: &Arc<()>,
) -> impl Iterator<Item = (WsConnectionId, &'a dyn WsSender)> + use<'a> {
    let current = state.filter(|state| {
        state
            .conversations
            .get(&target.conversation_id)
            .is_some_and(|(live, _)| {
                live.project_id == target.project_id && live.session_id == target.session_id
            })
            && state
                .active_turns
                .get(&target.conversation_id)
                .is_some_and(|turn| turn.matches_delivery(target, token))
    });
    current.into_iter().flat_map(move |state| {
        state.connections.iter().filter_map(move |(id, binding)| {
            let peer = binding.delivery.as_ref()?;
            (binding.conversation_id == target.conversation_id
                && binding.project_id.as_deref() == Some(target.project_id.as_str())
                && peer.session_id == target.session_id
                && caller_permits(
                    &peer.caller,
                    Some(&target.project_id),
                    Some(&target.session_id),
                ))
            .then_some((*id, peer.sender.as_ref()))
        })
    })
}

pub(super) fn enqueue<'a>(
    recipients: impl Iterator<Item = &'a dyn WsSender>,
    frame: impl FnOnce() -> Value,
) -> bool {
    let mut recipients = recipients.peekable();
    if recipients.peek().is_none() {
        return false;
    }
    let frame = frame().to_string();
    for sender in recipients {
        // The socket broker owns the write and handles refusals independently.
        drop(sender.send(WsFrame::Text(frame.clone())));
    }
    true
}
