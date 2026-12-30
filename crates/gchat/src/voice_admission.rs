//! Chat-owned routing of a voice recording through ordinary turn ingress.

use std::sync::{Arc, Weak};

use gobby_core::family::websocket::{WsConnection, WsConnectionId, WsHandlerError};
use serde_json::{Value, json};

use crate::ws_heartbeat::{ChatRuntime, ChatState, caller_permits};
use crate::ws_turn::TurnIdentity;

/// The verified chat binding that a voice recording began against.
#[derive(Clone)]
pub struct VoiceChatAdmission {
    target: Arc<TurnIdentity>,
}

impl VoiceChatAdmission {
    pub fn target(&self) -> &TurnIdentity {
        &self.target
    }
}

impl ChatRuntime {
    /// Bind a voice client to the chat target selected by the chat owner.
    pub async fn bind_voice_chat(
        &self,
        connection: &WsConnection,
        conversation: &str,
    ) -> Option<TurnIdentity> {
        self.voice_chat_target(connection, Some(conversation))
    }

    /// Read the socket's current live chat without replacing an audio admission.
    pub fn voice_chat_target(
        &self,
        connection: &WsConnection,
        conversation: Option<&str>,
    ) -> Option<TurnIdentity> {
        self.state().voice_chat_target(connection, conversation)
    }

    /// Capture the bound chat before transcribing. A later capture supersedes it.
    pub fn capture_voice_admission(
        &self,
        connection: &WsConnection,
        conversation: Option<&str>,
    ) -> Option<VoiceChatAdmission> {
        let mut state = self.state();
        let target = Arc::new(state.voice_chat_target(connection, conversation)?);
        state
            .voice_admissions
            .insert(connection.id, Arc::downgrade(&target));
        Some(VoiceChatAdmission { target })
    }

    pub async fn submit_voice_transcript(
        &self,
        connection: &WsConnection,
        admission: &VoiceChatAdmission,
        mut frame: Value,
    ) -> Result<(), WsHandlerError> {
        let host = self.turn_host.as_ref().ok_or(WsHandlerError)?;
        let fields = frame.as_object_mut().ok_or(WsHandlerError)?;
        let target = admission.target();
        for (field, value) in [
            ("conversation_id", &target.conversation_id),
            ("project_id", &target.project_id),
            ("session_id", &target.session_id),
        ] {
            fields.entry(field).or_insert_with(|| json!(value));
        }
        self.start_turn(connection, host, &frame, Some(admission))
            .await
    }
}

impl ChatState {
    pub(crate) fn voice_chat_target(
        &self,
        connection: &WsConnection,
        conversation: Option<&str>,
    ) -> Option<TurnIdentity> {
        let binding = self.connections.get(&connection.id)?;
        let id = &binding.conversation_id;
        if conversation.is_some_and(|conversation| conversation != id.as_str()) {
            return None;
        }
        let (live, _) = self.conversations.get(id)?;
        let delivery = binding.delivery.as_ref()?;
        if binding.project_id.as_deref() != Some(live.project_id.as_str())
            || delivery.session_id != live.session_id
            || !Arc::ptr_eq(&delivery.sender, &connection.sender)
            || !caller_permits(
                &connection.caller,
                Some(&live.project_id),
                Some(&live.session_id),
            )
        {
            return None;
        }
        Some(TurnIdentity {
            conversation_id: id.clone(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        })
    }

    pub(crate) fn voice_admission_matches(
        &self,
        connection: &WsConnection,
        admission: &VoiceChatAdmission,
    ) -> bool {
        let target = admission.target();
        self.voice_admissions
            .get(&connection.id)
            .and_then(Weak::upgrade)
            .is_some_and(|current| Arc::ptr_eq(&current, &admission.target))
            && self
                .voice_chat_target(connection, Some(&target.conversation_id))
                .as_ref()
                == Some(target)
    }

    pub(crate) fn forget_voice_admission(&mut self, connection: WsConnectionId) {
        self.voice_admissions.remove(&connection);
    }

    pub(crate) fn forget_voice_admissions_for(&mut self, conversation: &str) {
        self.voice_admissions.retain(|_, admission| {
            admission
                .upgrade()
                .is_some_and(|target| target.conversation_id != conversation)
        });
    }
}
