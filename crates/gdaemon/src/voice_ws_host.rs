use std::sync::Arc;
use std::time::Duration;

use gobby_chat::ws_observe::ObserveHost;
use gobby_chat::ws_heartbeat::{ChatRuntime, caller_permits};
use gobby_core::family::ConfigEpoch;
use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsHandlerError};
use gobby_core::route_family::BoxFut;
use gobby_voice::ws::{VoiceDestination, VoiceTarget, VoiceWsHost};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::websocket::broker::BroadcastBroker;

/// Daemon-owned engine controls shared across the voice connections.
pub trait VoiceModels: Send + Sync {
    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value>;
    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>);
    fn unload(&self);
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
}

impl VoiceWsHost for NativeVoiceWsHost {
    fn resolve<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async { None })
    }

    fn status(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) -> Map<String, Value> {
        Map::new()
    }

    fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {}

    fn max_message_bytes(&self) -> usize {
        self.max_message_bytes
    }

    fn transcription_timeout(&self) -> Duration {
        Duration::from_secs(120)
    }

    fn submit_transcript<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _target: &'a VoiceTarget,
        _destination: VoiceDestination<'a>,
        _request_id: &'a str,
        _text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Err(WsHandlerError) })
    }

    fn unload_if_idle(&self) {}

    fn broadcast_to_conversation<'a>(
        &'a self,
        _conversation_id: &'a str,
        _frame: Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

fn resolve_chat_target(
    chat: &ChatRuntime,
    connection: &WsConnection,
    requested: Option<&str>,
) -> Option<VoiceTarget> {
    let (conversation_id, bound_project) = chat.connection_conversation(connection.id)?;
    if requested.is_some_and(|id| id != conversation_id) {
        return None;
    }
    let conversation = chat.conversation(&conversation_id)?;
    if conversation.project_id != bound_project
        || !caller_permits(
            &connection.caller,
            Some(&conversation.project_id),
            Some(&conversation.session_id),
        )
    {
        return None;
    }
    Some(VoiceTarget {
        conversation_id,
        session_id: conversation.session_id,
        attached_session_id: None,
    })
}

async fn forward_transcript(
    ingress: &dyn WsClaimPort,
    connection: &WsConnection,
    target: &VoiceTarget,
    destination: VoiceDestination<'_>,
    request_id: &str,
    text: &str,
) -> Result<(), WsHandlerError> {
    let (message_type, frame) = match destination {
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
    };
    ingress.handle(connection, message_type, frame).await
}

#[cfg(test)]
mod tests;
