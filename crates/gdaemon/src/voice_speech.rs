//! Session speech delivered over the daemon's own WebSocket connections.

use std::sync::{Arc, Weak};

use gobby_chat::speech::ChatSpeech;
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use gobby_voice::engine::SpeechEngine;
use gobby_voice::reply_speech::EngineSpeech;
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerWire};
use gobby_voice::ws_models::VoiceModelRuntime;
use serde_json::json;

use crate::websocket::broker::{BroadcastBroker, ConnectionId};

/// The `voice.tts_clause_max_chars` default.
pub const DEFAULT_CHUNK_CHARS: usize = 180;

/// Adapts admitted web turns to the shared session listener and speech worker.
pub struct WebChatSpeech {
    attached: Arc<AttachedSpeech>,
    models: Arc<VoiceModelRuntime>,
}

impl WebChatSpeech {
    pub fn new(attached: Arc<AttachedSpeech>, models: Arc<VoiceModelRuntime>) -> Self {
        Self { attached, models }
    }
}

impl ChatSpeech for WebChatSpeech {
    fn set_speech<'a>(
        &'a self,
        connection: WsConnectionId,
        session_id: &'a str,
        enabled: bool,
    ) -> BoxFut<'a, ()> {
        Box::pin(self.attached.set_speech(connection, session_id, enabled))
    }

    fn final_reply<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reply_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.attached.queue_chat_reply(
                &target.session_id,
                &target.conversation_id,
                reply_id,
                text,
            );
        })
    }

    fn stop<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(self.attached.stop(session_id))
    }

    fn last_web_chat_released(&self) {
        self.models.unload();
    }
}

/// What synthesizes one reply.
pub struct ReplyEngine {
    pub engine: Arc<dyn SpeechEngine>,
    /// Maximum characters per synthesized chunk.
    pub max_chunk_chars: usize,
}

impl From<Arc<dyn SpeechEngine>> for ReplyEngine {
    fn from(engine: Arc<dyn SpeechEngine>) -> Self {
        Self {
            engine,
            max_chunk_chars: DEFAULT_CHUNK_CHARS,
        }
    }
}

/// Build the one speech object the daemon shares: replies are synthesized by the
/// engine current when they begin and written to their listeners through `broker`.
pub fn attached_speech<E: Into<ReplyEngine>>(
    broker: BroadcastBroker,
    engine: impl Fn() -> Option<E> + Send + Sync + 'static,
) -> Arc<AttachedSpeech> {
    Arc::new_cyclic(|attached| {
        AttachedSpeech::new(
            move |_session, _reply, audio| {
                let ReplyEngine {
                    engine,
                    max_chunk_chars,
                } = engine()?.into();
                Some(
                    Box::new(EngineSpeech::with_engine(engine, max_chunk_chars, audio))
                        as Box<dyn ReplySpeech>,
                )
            },
            BrokerWire {
                broker,
                attached: attached.clone(),
            },
        )
    })
}

/// Writes listener audio through the broker. It holds the speech object weakly,
/// because that object owns this wire.
struct BrokerWire {
    broker: BroadcastBroker,
    attached: Weak<AttachedSpeech>,
}

impl ListenerWire for BrokerWire {
    fn send_audio(
        &mut self,
        receipt: FrameReceipt,
        frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused> {
        let connection = receipt.listener().connection();
        let written = self
            .broker
            .send_to(broker_id(connection), frames.into())
            .ok_or(WsSendRefused)?;
        let attached = self.attached.clone();
        // The speech object calls this under its listener lock, so the receipt
        // must reach it from another task.
        tokio::spawn(async move {
            let written = written.await;
            let Some(attached) = attached.upgrade() else {
                return;
            };
            match written {
                Ok(()) => attached.written(receipt),
                Err(_) => {
                    attached.disconnect(connection).await;
                }
            }
        });
        Ok(())
    }

    fn finish(&mut self, listener: Listener, reply_id: &str, outcome: ListenerOutcome) {
        let error = match outcome {
            ListenerOutcome::Finished => return,
            ListenerOutcome::Failed => "TTS synthesis failed",
            ListenerOutcome::FellBehind => "Speech listener fell behind",
        };
        let status = json!({
            "type": "tts_status",
            "status": "error",
            "error": error,
            "reply_id": reply_id,
        });
        // A connection that is already gone has nobody left to tell.
        let _ = self.broker.send_to(
            broker_id(listener.connection()),
            vec![WsFrame::Text(status.to_string())],
        );
    }
}

fn broker_id(connection: WsConnectionId) -> ConnectionId {
    ConnectionId::new(connection.get())
}
