//! Dormant attached-session speech observation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::family::websocket::WsConnectionId;
use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::reply_speech::{ReplyAudio, SpeechOutcome};
use crate::stream::{FrameReceipt, ListenerWire};

/// Speech for one reply, created only when a session has text to speak.
/// Dropping the reply must release its speech resources and cancel queued output.
pub trait ReplySpeech: Send {
    /// Feed the new part of a reply.
    fn feed(&mut self, text: &str) -> Result<(), VoiceError>;

    /// Finish speaking the reply. The observer may cancel this future.
    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>>;
}

type SpeechFactory =
    dyn Fn(&str, &str, Box<dyn ReplyAudio>) -> Option<Box<dyn ReplySpeech>> + Send + Sync;

/// RED 4805 stub: reply audio reaches no listener.
struct Discard;

impl ReplyAudio for Discard {
    fn audio(&mut self, _sample_rate: u32, _pcm: &[u8]) {}

    fn finish(&mut self, _outcome: SpeechOutcome) {}
}

#[derive(Default)]
struct Reply {
    offset: usize,
    speech: Option<Box<dyn ReplySpeech>>,
}

#[derive(Default)]
struct Replies {
    active: HashMap<String, Reply>,
    failed: Option<String>,
    speech_lifetime: Option<CancellationToken>,
}

impl Replies {
    fn retire_cancelled_speech(&mut self) {
        if self
            .speech_lifetime
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            self.speech_lifetime = None;
            for reply in self.active.values_mut() {
                reply.speech = None;
            }
        }
    }
}

#[derive(Default)]
struct SessionSpeech {
    replies: Arc<tokio::sync::Mutex<Replies>>,
    released: CancellationToken,
}

/// Owns admitted sessions' modes and speech replies.
#[derive(Default)]
pub struct AttachedSpeech {
    speech: Option<Box<SpeechFactory>>,
    sessions: Mutex<HashMap<String, Arc<SessionSpeech>>>,
    /// Serializes awaited cancellations. Each caller announces idle when it
    /// returns, so none may return while another is still retiring speech.
    cancelling: Arc<tokio::sync::Mutex<()>>,
}

impl AttachedSpeech {
    /// Create an observer with a lazy speech factory, called with the session
    /// and reply IDs. A default observer has no speech service and reports mode off.
    pub fn new(
        speech: impl Fn(&str, &str, Box<dyn ReplyAudio>) -> Option<Box<dyn ReplySpeech>>
        + Send
        + Sync
        + 'static,
        _wire: impl ListenerWire + Send + 'static,
    ) -> Self {
        Self {
            speech: Some(Box::new(speech)),
            ..Self::default()
        }
    }

    /// RED 4805 stub: focus is ignored.
    pub fn focus(&self, _connection: WsConnectionId, _session_id: Option<&str>) {}

    /// RED 4805 stub: the session-wide mode of the base.
    pub async fn set_speech(&self, _connection: WsConnectionId, session_id: &str, enabled: bool) {
        if enabled {
            self.set_mode(session_id, true);
        } else {
            self.disable(session_id).await;
        }
    }

    /// RED 4805 stub: pins are ignored.
    pub fn set_pinned(&self, _connection: WsConnectionId, _pinned: bool) {}

    /// RED 4805 stub: receipts are ignored.
    pub fn written(&self, _receipt: FrameReceipt) {}

    /// RED 4805 stub: no listener state.
    pub async fn disconnect(&self, _connection: WsConnectionId) -> Option<String> {
        None
    }

    /// RED 4805 stub: the final-reply entry does not exist yet.
    pub async fn speak_final_reply(
        &self,
        _session_id: &str,
        _reply_id: &str,
        _text: &str,
    ) -> Result<(), VoiceError> {
        Ok(())
    }

    /// Set the mode for an already resolved session.
    pub fn set_mode(&self, session_id: &str, enabled: bool) {
        if enabled && self.speech.is_some() {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if !sessions.contains_key(session_id) {
                sessions.insert(session_id.to_owned(), Arc::default());
            }
        } else {
            self.release(session_id);
        }
    }

    /// Cancel speech while preserving its offsets for the resolved session.
    pub async fn stop(&self, session_id: &str) {
        let cancelling = Arc::clone(&self.cancelling).lock_owned().await;
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(session_id)
            .map(|session| {
                session.released.cancel();
                let replacement = Arc::new(SessionSpeech {
                    replies: Arc::clone(&session.replies),
                    released: CancellationToken::new(),
                });
                std::mem::replace(session, replacement)
            });
        if let Some(old) = old {
            retire(cancelling, old).await;
        }
    }

    /// Release the resolved session and its speech state without waiting for
    /// retirement. Callers that announce idle afterwards use [`Self::disable`].
    pub fn release(&self, session_id: &str) {
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
        if let Some(old) = old {
            old.released.cancel();
        }
    }

    /// Turn the resolved session's mode off and return once its speech is
    /// retired, so no audio follows.
    pub async fn disable(&self, session_id: &str) {
        let cancelling = Arc::clone(&self.cancelling).lock_owned().await;
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
        if let Some(old) = old {
            old.released.cancel();
            retire(cancelling, old).await;
        }
    }

    /// Release every enabled session during Voice deactivation.
    pub fn drain(&self) {
        let retired =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(PoisonError::into_inner));
        for session in retired.into_values() {
            session.released.cancel();
        }
    }
}

impl AttachedVoice for AttachedSpeech {
    fn is_voice_mode(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(session_id)
    }

    fn feed_attached_session<'a>(
        &'a self,
        session_id: &'a str,
        message: &'a Map<String, Value>,
        complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>> {
        Box::pin(async move {
            let Some(factory) = self.speech.as_deref() else {
                return Ok(());
            };
            let Some((id, content)) = assistant_reply(message) else {
                return Ok(());
            };
            let session = self
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(session_id)
                .cloned();
            let Some(session) = session else {
                return Ok(());
            };
            let mut replies = session.replies.lock().await;
            if session.released.is_cancelled() || replies.failed.as_deref() == Some(id) {
                return Ok(());
            }
            replies.retire_cancelled_speech();
            replies
                .speech_lifetime
                .get_or_insert_with(|| session.released.clone());
            let mut reply = replies.active.remove(id).unwrap_or_default();
            let fed = feed_delta(&mut reply, content, || {
                factory(session_id, id, Box::new(Discard))
            });
            if !complete {
                replies.active.insert(id.to_owned(), reply);
                return fed;
            }

            let result = if let (Ok(()), Some(speech)) = (&fed, reply.speech.as_mut()) {
                tokio::select! {
                    biased;
                    () = session.released.cancelled() => Ok(()),
                    result = speech.flush() => result.map_err(|_| VoiceError::Failed("flush".into())),
                }
            } else {
                fed
            };
            // The transcript owner delivers completions once. Keep only the most
            // recent failure to suppress an immediate repeat during retirement.
            if result.is_err() {
                replies.failed = Some(id.to_owned());
            }
            result
        })
    }
}

/// Retire a cancelled session's speech in its own task, which keeps the
/// cancellation lock until done. Dropping the caller can neither skip the
/// retirement nor let another cancellation return before it.
async fn retire(cancelling: tokio::sync::OwnedMutexGuard<()>, old: Arc<SessionSpeech>) {
    let retirement = tokio::spawn(async move {
        let _cancelling = cancelling;
        old.replies.lock().await.retire_cancelled_speech();
    });
    let _ = retirement.await;
}

fn assistant_reply(message: &Map<String, Value>) -> Option<(&str, &str)> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let id = message.get("id")?.as_str()?;
    let content = message.get("content")?.as_str()?;
    Some((id, content))
}

fn feed_delta(
    reply: &mut Reply,
    content: &str,
    factory: impl FnOnce() -> Option<Box<dyn ReplySpeech>>,
) -> Result<(), VoiceError> {
    // The transcript offset counts Unicode scalar values, as Python's string index does.
    let Some((start, _)) = content.char_indices().nth(reply.offset) else {
        return Ok(());
    };
    let delta = &content[start..];
    reply.offset += delta.chars().count();
    if !delta.trim().is_empty() {
        if reply.speech.is_none() {
            reply.speech = factory();
        }
        if let Some(speech) = reply.speech.as_mut() {
            speech
                .feed(delta)
                .map_err(|_| VoiceError::Failed("feed".into()))?;
        }
    }
    Ok(())
}
