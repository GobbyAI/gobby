//! Dormant speech port for web chat replies. The host binds a voice adapter.

use std::sync::Arc;

use gobby_core::family::websocket::WsConnectionId;
use gobby_core::route_family::BoxFut;

use crate::ws_heartbeat::{ChatRuntime, ChatState};
use crate::ws_turn::TurnIdentity;

/// Best-effort speech for web chat sessions. Every call receives an identity the
/// caller is already admitted to. `final_reply` runs inside the cancellable turn
/// just before its done frame, so implementations enqueue the work and return
/// promptly.
pub trait ChatSpeech: Send + Sync {
    /// Records the client's speech choice for the session, from `tts_enabled`.
    fn set_speech<'a>(
        &'a self,
        connection: WsConnectionId,
        session_id: &'a str,
        enabled: bool,
    ) -> BoxFut<'a, ()>;

    /// Hands over the whole non-blank reply and its admitted turn identity, once.
    fn final_reply<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reply_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, ()>;

    /// Stops any speech for the session; called wherever its chat is cancelled.
    fn stop<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, ()>;

    /// Queues model retirement when the chat owner releases the last web chat.
    fn last_web_chat_released(&self) {}
}

impl ChatRuntime {
    pub fn with_speech(mut self, speech: Arc<dyn ChatSpeech>) -> Self {
        self.speech = Some(speech);
        self
    }

    pub(crate) fn release_web_voice(&self, state: &mut ChatState, conversation: &str) {
        if state.web_conversations.remove(conversation)
            && state.web_conversations.is_empty()
            && !*state.intake_closed.borrow()
            && let Some(speech) = &self.speech
        {
            speech.last_web_chat_released();
        }
    }
}
