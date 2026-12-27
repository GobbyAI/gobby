//! Answers the responder's messages in persistent chat sessions (Python's
//! `ChatSessionCommsBackend`, `src/gobby/communications/chat_backend.py`). Dormant until the
//! daemon runs the responder.

use std::sync::Arc;

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::responder::{BackendReply, ResponderBackend, ResponderContext};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use tokio::sync::watch;
use uuid::Uuid;

use super::chat_backend::ChatComms;

/// The answer when a chat's turn could not be stopped. The chat stays the conversation's own.
pub const NOT_RESET: &str = "The conversation could not be reset. Please try again.";

/// What the backend runs its chats with.
pub struct ChatSessionParts {
    pub runtime: Arc<ChatRuntime>,
    pub comms: Arc<dyn ChatComms>,
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    pub config: watch::Receiver<ConfigEpoch>,
}

/// One chat for each comms session, found again until the daemon stops.
pub struct ChatSessionBackend;

impl ChatSessionBackend {
    pub fn new(_: ChatSessionParts) -> Self {
        Self
    }
}

impl ResponderBackend for ChatSessionBackend {
    fn run_turn(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }

    fn new_session(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }

    fn reset_session(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }

    fn stop_turn(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }

    fn status(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }

    fn help(&self, _: ResponderContext) -> BackendReply<'_> {
        Box::pin(async { Ok(None) })
    }
}
