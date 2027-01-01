//! Chat-owned routing of a voice recording through ordinary turn ingress.

use std::sync::{Arc, Weak};

use gobby_core::family::websocket::{WsConnection, WsConnectionId, WsHandlerError};
use serde_json::{Value, json};

use crate::ws_config::ConfigTarget;
use crate::ws_heartbeat::{ChatBinding, ChatRuntime, ChatState, caller_permits};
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
    /// Whether this socket can receive speech status for the live target.
    pub fn voice_broadcast_recipient(
        &self,
        connection: WsConnectionId,
        target: &TurnIdentity,
    ) -> bool {
        let state = self.state();
        let Some(binding) = state.connections.get(&connection) else {
            return false;
        };
        let Some(delivery) = &binding.delivery else {
            return false;
        };
        !binding.voice_prefill
            && binding.conversation_id == target.conversation_id
            && binding.project_id.as_deref() == Some(target.project_id.as_str())
            && delivery.session_id == target.session_id
            && caller_permits(
                &delivery.caller,
                Some(&target.project_id),
                Some(&target.session_id),
            )
            && state
                .conversations
                .get(&target.conversation_id)
                .is_some_and(|(live, _)| {
                    live.project_id == target.project_id && live.session_id == target.session_id
                })
    }

    /// Prefill an audio target selected by the chat owner for this socket.
    pub async fn bind_voice_chat(
        &self,
        connection: &WsConnection,
        conversation: &str,
    ) -> Option<TurnIdentity> {
        {
            let state = self.state();
            if !state.voice_connection_is_open(connection)
                || state.has_other_binding(connection.id, conversation)
            {
                return None;
            }
        }
        let _guard = self
            .configuration_lock(&ConfigTarget::Conversation(conversation.to_owned()))
            .lock_owned()
            .await;
        if let Some(target) = self.voice_chat_target(connection, Some(conversation)) {
            return Some(target);
        }
        let target = self
            .turn_host
            .as_ref()?
            .resolve(conversation, None)
            .await
            .ok()
            .flatten()
            .filter(|target| {
                target.conversation_id == conversation
                    && caller_permits(
                        &connection.caller,
                        Some(&target.project_id),
                        Some(&target.session_id),
                    )
                    && self.active_target_matches(target)
                    && self.pending_target_matches(conversation, Some(target))
            });
        let mut state = self.state();
        if !state.voice_connection_is_open(connection)
            || *state.intake_closed.borrow()
            || state.has_other_binding(connection.id, conversation)
        {
            return None;
        }
        let previous = state.voice_chat_target(connection, Some(conversation));
        if state
            .connections
            .get(&connection.id)
            .is_some_and(|binding| binding.voice_prefill)
            && previous.as_ref() != target.as_ref()
        {
            state.connections.remove(&connection.id);
            state.forget_voice_admission(connection.id);
            return None;
        }
        let target = target?;
        let live = state.conversations.get(conversation).map(|(live, _)| live);
        if live.is_some_and(|live| {
            live.project_id != target.project_id || live.session_id != target.session_id
        }) {
            return None;
        }
        let mut binding = ChatBinding::for_connection(
            target.conversation_id.clone(),
            Some(target.project_id.clone()),
            Some(target.session_id.clone()),
            &connection.caller,
            &connection.sender,
        );
        binding.voice_prefill = live.is_none();
        state.forget_voice_admission(connection.id);
        state.connections.insert(connection.id, binding);
        Some(target)
    }

    /// Read the socket's current live chat without replacing an audio admission.
    pub fn voice_chat_target(
        &self,
        connection: &WsConnection,
        conversation: Option<&str>,
    ) -> Option<TurnIdentity> {
        let state = self.state();
        let target = state.voice_chat_target(connection, conversation)?;
        state
            .conversations
            .contains_key(&target.conversation_id)
            .then_some(target)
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
    ) -> Result<bool, WsHandlerError> {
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
    fn has_other_binding(&self, connection_id: WsConnectionId, conversation: &str) -> bool {
        self.connections
            .get(&connection_id)
            .is_some_and(|binding| binding.conversation_id != conversation)
    }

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
        let delivery = binding.delivery.as_ref()?;
        let project = binding.project_id.as_deref()?;
        let session = delivery.session_id.as_str();
        let verified = match self.conversations.get(id) {
            Some((live, _)) => live.project_id == project && live.session_id == session,
            None => binding.voice_prefill && self.voice_connection_is_open(connection),
        };
        if !verified
            || !Arc::ptr_eq(&delivery.sender, &connection.sender)
            || !caller_permits(&connection.caller, Some(project), Some(session))
        {
            return None;
        }
        Some(TurnIdentity {
            conversation_id: id.clone(),
            project_id: project.to_owned(),
            session_id: session.to_owned(),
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
