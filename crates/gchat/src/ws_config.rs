//! Configuration messages owned by the shared chat runtime.

use gobby_core::family::websocket::{WsClaim, WsSchedule};

use crate::ws_heartbeat::ChatRuntime;

pub(crate) const fn config_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

/// Settings staged for a conversation's next chat session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingChatConfig {
    pub mode: Option<String>,
}

impl ChatRuntime {
    pub fn pending_configuration(&self, _conversation_id: &str) -> Option<PendingChatConfig> {
        None
    }
}
