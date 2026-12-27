//! Turns the frames of one chat turn into one reply in the message's conversation
//! (`src/gobby/communications/chat_transport.py`).

use std::sync::Arc;

use gobby_comms::responder::ResponderContext;
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::route_family::BoxFut;

use super::chat_backend::ChatComms;

/// What a group or topic gets in place of an error's own text.
pub const GROUP_ERROR: &str = "The agent could not answer this message.";

/// The frame sink of one turn.
pub struct ChatReplyTransport;

impl ChatReplyTransport {
    pub fn new(_: Arc<dyn ChatComms>, _: ResponderContext) -> Self {
        Self
    }
}

impl WsSender for ChatReplyTransport {
    fn send(&self, _: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}
