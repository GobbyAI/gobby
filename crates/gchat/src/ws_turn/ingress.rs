//! Admission of WebSocket text and transcribed voice turns.

use std::sync::Arc;

use gobby_core::family::websocket::{WsConnection, WsHandlerError};
use serde_json::Value;
use uuid::Uuid;

use super::{
    PROVIDERS, TurnDelivery, TurnHost, TurnRequest, closed_web_turn_error, error, field, permits,
};
use crate::voice_admission::VoiceChatAdmission;
use crate::ws_config::ConfigTarget;
use crate::ws_heartbeat::ChatRuntime;

impl ChatRuntime {
    pub(crate) async fn start_turn(
        &self,
        connection: &WsConnection,
        host: &Arc<dyn TurnHost>,
        frame: &Value,
        voice_admission: Option<&VoiceChatAdmission>,
    ) -> Result<(), WsHandlerError> {
        let sender = connection.sender.as_ref();
        let request_id = field(frame, "request_id").unwrap_or_default();
        if self.intake_is_closed() {
            return closed_web_turn_error(sender, request_id, field(frame, "conversation_id"))
                .await;
        }
        let provider = field(frame, "provider");
        if provider.is_none() && frame.get("provider").is_some_and(|value| !value.is_null()) {
            return error(sender, request_id, "Invalid provider").await;
        }
        if let Some(provider) = provider
            && !PROVIDERS.contains(&provider)
        {
            return error(
                sender,
                request_id,
                &format!("Invalid provider '{provider}'"),
            )
            .await;
        }
        let effort = frame
            .get("reasoning_effort")
            .filter(|value| !value.is_null());
        let effort = match effort {
            Some(value) => match value.as_str().filter(|effort| {
                !effort.is_empty()
                    && effort.len() <= 16
                    && effort.bytes().all(|byte| byte.is_ascii_lowercase())
            }) {
                Some(effort) => Some(effort),
                None => return error(sender, request_id, "Invalid reasoning effort").await,
            },
            None => None,
        };
        let content = field(frame, "content").unwrap_or_default();
        let blocks = frame.get("content_blocks").and_then(Value::as_array);
        if (content.trim().is_empty() && blocks.is_none_or(Vec::is_empty))
            || frame.get("attachments").is_some_and(|value| {
                !value.is_null() && value.as_array().is_none_or(|items| !items.is_empty())
            })
        {
            return error(sender, request_id, "Invalid chat content or attachments").await;
        }
        let id = field(frame, "conversation_id")
            .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
        let lock = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
        let guard = lock.clone().lock_owned().await;
        let target = if let Some(admission) = voice_admission {
            if admission.target().conversation_id != id
                || !self.state().voice_admission_matches(connection, admission)
            {
                return error(sender, request_id, "Chat target is unavailable").await;
            }
            if self.live_target(&id).is_none()
                && host
                    .resolve(&id, Some(&admission.target().session_id))
                    .await
                    .ok()
                    .flatten()
                    .as_ref()
                    != Some(admission.target())
            {
                return error(sender, request_id, "Chat target is unavailable").await;
            }
            Some(admission.target().clone())
        } else {
            match self.live_target(&id) {
                Some(target) => Some(target),
                None => match host.resolve(&id, None).await {
                    Ok(target) => target,
                    Err(_) => return error(sender, request_id, "Chat target is unavailable").await,
                },
            }
        };
        let Some(target) = target.filter(|target| {
            permits(connection, frame, &id, target) && self.active_target_matches(target)
        }) else {
            return error(sender, request_id, "Chat target is unavailable").await;
        };
        if !self.pending_target_matches(&id, Some(&target)) {
            return error(sender, request_id, "Chat target is unavailable").await;
        }
        let speech_preference = frame.get("tts_enabled").and_then(Value::as_bool);
        if voice_admission.is_none()
            && let (Some(speech), Some(enabled)) = (&self.speech, speech_preference)
        {
            speech
                .set_speech(connection.id, &target.session_id, enabled)
                .await;
        }
        let request = TurnRequest {
            target,
            request_id: request_id.to_owned(),
            message_id: field(frame, "message_id").map(str::to_owned),
            provider: provider.map(str::to_owned),
            model: field(frame, "model").map(str::to_owned),
            content: content.to_owned(),
            content_blocks: blocks.cloned().unwrap_or_default(),
            pending: self.pending_configuration(&id),
            live_config: self.live_configuration(&id),
            injected_context: field(frame, "inject_context").map(str::to_owned),
        };
        let mut delivery = TurnDelivery::new(connection.sender.clone(), Some(connection));
        delivery.voice_admission = voice_admission.cloned();
        if voice_admission.is_some() {
            delivery.voice_speech = speech_preference;
        }
        self.admit_preparation(host, request, delivery, &connection.caller, effort, lock)
            .await;
        drop(guard);
        Ok(())
    }
}
