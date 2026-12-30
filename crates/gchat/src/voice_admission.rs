//! Chat-owned routing of a voice recording through ordinary turn ingress.

use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsHandlerError};
use serde_json::Value;

use crate::ws_heartbeat::ChatRuntime;
use crate::ws_turn::TurnIdentity;

pub struct VoiceChatAdmission {
    target: TurnIdentity,
}

impl VoiceChatAdmission {
    pub fn target(&self) -> &TurnIdentity {
        &self.target
    }
}

impl ChatRuntime {
    pub fn capture_voice_admission(
        &self,
        connection: &WsConnection,
        conversation: &str,
    ) -> Option<VoiceChatAdmission> {
        let (id, _) = self.connection_conversation(connection.id)?;
        if id != conversation {
            return None;
        }
        self.live_target(&id)
            .map(|target| VoiceChatAdmission { target })
    }

    pub async fn submit_voice_transcript(
        &self,
        connection: &WsConnection,
        _admission: &VoiceChatAdmission,
        frame: Value,
    ) -> Result<(), WsHandlerError> {
        self.handle(connection, "chat_message", frame).await
    }
}
