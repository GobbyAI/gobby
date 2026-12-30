use std::sync::Arc;
use std::time::Duration;

use gobby_chat::voice_admission::VoiceChatAdmission;
use gobby_chat::ws_heartbeat::{ChatRuntime, caller_permits};
use gobby_chat::ws_observe::{ObserveHost, ObservedSessionType};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::family::ConfigEpoch;
use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsConversationIds, WsHandlerError};
use gobby_core::route_family::BoxFut;
use gobby_voice::ws::{VoiceAudioTarget, VoiceDestination, VoiceTarget, VoiceWsHost};
use gobby_voice::ws_models::VoiceModelRuntime;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::websocket::broker::{Batch, BroadcastBroker};

/// Daemon-owned engine controls shared across the voice connections.
pub trait VoiceModels: Send + Sync {
    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value>;
    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>);
    fn unload(&self);
}

impl VoiceModels for VoiceModelRuntime {
    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        VoiceModelRuntime::status(self, want_stt, want_tts)
    }

    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>) {
        VoiceModelRuntime::prepare(self, want_stt, want_tts);
    }

    fn unload(&self) {
        VoiceModelRuntime::unload(self);
    }
}

/// Binds Voice WebSocket claims to the same chat runtime as direct chat traffic.
pub struct NativeVoiceWsHost {
    chat: Arc<ChatRuntime>,
    observe: Option<Arc<dyn ObserveHost>>,
    models: Arc<dyn VoiceModels>,
    broker: BroadcastBroker,
    config: watch::Receiver<ConfigEpoch>,
    max_message_bytes: usize,
}

impl NativeVoiceWsHost {
    pub fn new(
        chat: Arc<ChatRuntime>,
        observe: Option<Arc<dyn ObserveHost>>,
        models: Arc<dyn VoiceModels>,
        broker: BroadcastBroker,
        config: watch::Receiver<ConfigEpoch>,
        max_message_bytes: usize,
    ) -> Self {
        Self {
            chat,
            observe,
            models,
            broker,
            config,
            max_message_bytes,
        }
    }

    async fn resolve_attached(
        &self,
        connection: &WsConnection,
        requested: Option<&str>,
    ) -> Option<VoiceTarget> {
        let binding = self.chat.observed_session(connection.id)?;
        if requested.is_some_and(|id| id != binding.session_id) {
            return None;
        }
        let session = self
            .observe
            .as_ref()?
            .session(&connection.caller, &binding.session_id)
            .await
            .ok()??;
        if session.session_type != ObservedSessionType::Terminal
            || session.project_id != binding.project_id
            || !caller_permits(
                &connection.caller,
                Some(&session.project_id),
                Some(&binding.session_id),
            )
            || self.chat.observed_session(connection.id).as_ref() != Some(&binding)
        {
            return None;
        }
        Some(VoiceTarget {
            conversation_id: binding.session_id.clone(),
            project_id: binding.project_id,
            session_id: binding.session_id.clone(),
            attached_session_id: Some(binding.session_id),
        })
    }
}

impl VoiceWsHost for NativeVoiceWsHost {
    fn permits_model_controls(&self, connection: &WsConnection) -> bool {
        caller_permits(&connection.caller, None, None)
    }

    fn resolve<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async move {
            if conversation_id.is_some()
                && let Some(target) = self.resolve_attached(connection, conversation_id).await
            {
                return Some(target);
            }
            if let Some(target) = resolve_chat_target(&self.chat, connection, conversation_id) {
                return Some(target);
            }
            if conversation_id.is_none() {
                return self.resolve_attached(connection, None).await;
            }
            None
        })
    }

    fn resolve_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceAudioTarget>> {
        Box::pin(async move {
            let (target, first_audio) = match self.resolve(connection, conversation_id).await {
                Some(target) if target.attached_session_id.is_some() => {
                    return Some(VoiceAudioTarget::new(target));
                }
                Some(target) => (target, false),
                None => {
                    let requested = conversation_id.filter(|id| !id.is_empty())?;
                    let target = self.chat.bind_voice_chat(connection, requested).await?;
                    (chat_voice_target(target), true)
                }
            };
            let admission = self
                .chat
                .capture_voice_admission(connection, Some(&target.conversation_id))?;
            let target = chat_voice_target(admission.target().clone());
            Some(VoiceAudioTarget::with_owner(target, admission, first_audio))
        })
    }

    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        self.models.status(want_stt, want_tts)
    }

    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>) {
        self.models.prepare(want_stt, want_tts);
    }

    fn max_message_bytes(&self) -> usize {
        self.max_message_bytes
    }

    fn transcription_timeout(&self) -> Duration {
        self.config
            .borrow()
            .active_values
            .get("voice.transcription_timeout_seconds")
            .and_then(Value::as_f64)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|duration| !duration.is_zero())
            .unwrap_or(Duration::from_secs(120))
    }

    fn submit_transcript<'a>(
        &'a self,
        connection: &'a WsConnection,
        target: &'a VoiceTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if matches!(&destination, VoiceDestination::Conversation { .. })
                || self
                    .resolve(connection, Some(&target.conversation_id))
                    .await
                    .as_ref()
                    != Some(target)
            {
                return Err(WsHandlerError);
            }
            forward_transcript(
                self.chat.as_ref(),
                connection,
                target,
                destination,
                request_id,
                text,
            )
            .await
        })
    }

    fn submit_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        recording: &'a VoiceAudioTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
        enable_speech: bool,
    ) -> BoxFut<'a, Result<bool, WsHandlerError>> {
        Box::pin(async move {
            if matches!(&destination, VoiceDestination::Conversation { .. }) {
                let admission = recording
                    .owner::<VoiceChatAdmission>()
                    .ok_or(WsHandlerError)?;
                let (_, mut frame) =
                    transcript_frame(recording.target(), destination, request_id, text);
                if enable_speech {
                    frame["tts_enabled"] = json!(true);
                }
                return self
                    .chat
                    .submit_voice_transcript(connection, admission, frame)
                    .await;
            }
            if recording.defers_speech() {
                return Err(WsHandlerError);
            }
            self.submit_transcript(
                connection,
                recording.target(),
                destination,
                request_id,
                text,
            )
            .await
            .map(|()| true)
        })
    }

    fn unload_if_idle(&self) {
        if self.chat.web_chat_idle() {
            self.models.unload();
        }
    }

    fn broadcast_to_conversation<'a>(
        &'a self,
        target: &'a VoiceTarget,
        frame: Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if let Ok(batch) = Batch::text(frame.to_string().into()) {
                let chat_target = TurnIdentity {
                    conversation_id: target.conversation_id.clone(),
                    project_id: target.project_id.clone(),
                    session_id: target.session_id.clone(),
                };
                self.broker.publish_where(&batch, &|connection| {
                    if target.attached_session_id.is_some() {
                        self.chat
                            .observed_session(connection)
                            .is_some_and(|binding| {
                                binding.session_id == target.session_id
                                    && binding.project_id == target.project_id
                                    && self.chat.connection_permits(
                                        connection,
                                        &binding.project_id,
                                        &binding.session_id,
                                    )
                            })
                    } else {
                        self.chat
                            .voice_broadcast_recipient(connection, &chat_target)
                    }
                });
            }
        })
    }
}

fn resolve_chat_target(
    chat: &ChatRuntime,
    connection: &WsConnection,
    requested: Option<&str>,
) -> Option<VoiceTarget> {
    chat.voice_chat_target(connection, requested)
        .map(chat_voice_target)
}

fn chat_voice_target(conversation: TurnIdentity) -> VoiceTarget {
    VoiceTarget {
        conversation_id: conversation.conversation_id,
        project_id: conversation.project_id,
        session_id: conversation.session_id,
        attached_session_id: None,
    }
}

async fn forward_transcript(
    ingress: &dyn WsClaimPort,
    connection: &WsConnection,
    target: &VoiceTarget,
    destination: VoiceDestination<'_>,
    request_id: &str,
    text: &str,
) -> Result<(), WsHandlerError> {
    let (message_type, frame) = transcript_frame(target, destination, request_id, text);
    ingress.handle(connection, message_type, frame).await
}

fn transcript_frame(
    target: &VoiceTarget,
    destination: VoiceDestination<'_>,
    request_id: &str,
    text: &str,
) -> (&'static str, Value) {
    match destination {
        VoiceDestination::Conversation { project_id } => {
            let mut frame = json!({
                "type": "chat_message",
                "conversation_id": target.conversation_id,
                "session_id": target.session_id,
                "request_id": request_id,
                "content": text,
            });
            if let Some(project_id) = project_id {
                frame["project_id"] = json!(project_id);
            }
            ("chat_message", frame)
        }
        VoiceDestination::AttachedSession { session_id } => (
            "send_to_cli_session",
            json!({
                "type": "send_to_cli_session",
                "session_id": session_id,
                "client_message_id": request_id,
                "content": text,
            }),
        ),
    }
}

#[cfg(test)]
mod tests;
