//! Dormant attached-session speech: each turn's final reply, spoken to listeners.
//!
//! Unlike Python, which speaks every streamed assistant message to the whole
//! conversation, only a turn's final reply is spoken, and only to the listeners
//! that turned speech on for its session (owner rulings 6c5d0eaa, b50d97ef).

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use serde_json::{Map, Value};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::reply_speech::{ReplyAudio, SpeechOutcome};
use crate::stream::{
    FrameReceipt, Listener, ListenerOutcome, ListenerStreams, ListenerWire, ReplyListeners,
};

/// Speech for one reply, created only when a listener takes it.
/// Dropping the reply must release its speech resources and cancel queued output.
pub trait ReplySpeech: Send {
    /// Feed the reply's text.
    fn feed(&mut self, text: &str) -> Result<(), VoiceError>;

    /// Finish speaking the reply. The observer may cancel this future.
    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>>;
}

type SpeechFactory =
    dyn Fn(&str, &str, Box<dyn ReplyAudio>) -> Option<Box<dyn ReplySpeech>> + Send + Sync;

/// Listener state and its transport. The lock is a leaf: it is never held
/// across an await or while a reply's speech is dropped.
struct Listeners {
    streams: ListenerStreams,
    wire: Box<dyn ListenerWire + Send>,
    /// Each heard session's latest reply, until its turn's Stop takes it.
    replies: HashMap<String, TurnReply>,
}

/// The last text of a turn's completed assistant message.
struct TurnReply {
    id: String,
    text: String,
}

/// The transport of an observer built without one: it takes nothing.
struct Unwired;

impl ListenerWire for Unwired {
    fn send_audio(
        &mut self,
        _receipt: FrameReceipt,
        _frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused> {
        Err(WsSendRefused)
    }

    fn finish(&mut self, _listener: Listener, _reply_id: &str, _outcome: ListenerOutcome) {}
}

impl Default for Listeners {
    fn default() -> Self {
        Self {
            streams: ListenerStreams::default(),
            wire: Box::new(Unwired),
            replies: HashMap::new(),
        }
    }
}

type Shared = Arc<Mutex<Listeners>>;

fn lock(listeners: &Shared) -> Locked<'_> {
    Locked(listeners.lock().unwrap_or_else(PoisonError::into_inner))
}

/// The locked listener state. Unlocking drops the reply of every session that no
/// listener hears any more, whichever change left it unheard.
struct Locked<'a>(MutexGuard<'a, Listeners>);

impl Deref for Locked<'_> {
    type Target = Listeners;

    fn deref(&self) -> &Listeners {
        &self.0
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut Listeners {
        &mut self.0
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let Listeners {
            streams, replies, ..
        } = &mut *self.0;
        replies.retain(|session, _| streams.is_spoken(session));
    }
}

/// One reply's audio, delivered to the listeners selected when it began.
struct ListenerAudio {
    listeners: Shared,
    reply: ReplyListeners,
}

impl ReplyAudio for ListenerAudio {
    fn audio(&mut self, sample_rate: u32, pcm: &[u8]) {
        let mut listeners = lock(&self.listeners);
        let Listeners { streams, wire, .. } = &mut *listeners;
        streams.push(&mut self.reply, sample_rate, pcm, wire.as_mut());
    }

    fn finish(&mut self, outcome: SpeechOutcome) {
        let outcome = match outcome {
            SpeechOutcome::Finished => ListenerOutcome::Finished,
            SpeechOutcome::Failed => ListenerOutcome::Failed,
        };
        let mut listeners = lock(&self.listeners);
        let Listeners { streams, wire, .. } = &mut *listeners;
        streams.finish(&mut self.reply, outcome, wire.as_mut());
    }
}

impl Drop for ListenerAudio {
    fn drop(&mut self) {
        lock(&self.listeners).streams.abandon(&mut self.reply);
    }
}

#[derive(Default)]
struct SessionSpeech {
    /// Held while one of the session's replies speaks; taking it after a
    /// cancellation proves that reply's speech was dropped.
    speaking: Arc<tokio::sync::Mutex<()>>,
    released: CancellationToken,
}

/// Owns listeners' speech settings and each session's reply speech.
#[derive(Default)]
pub struct AttachedSpeech {
    speech: Option<Box<SpeechFactory>>,
    listeners: Shared,
    sessions: Mutex<HashMap<String, Arc<SessionSpeech>>>,
    /// Serializes awaited cancellations. Each caller announces idle when it
    /// returns, so none may return while another is still retiring speech.
    cancelling: Arc<tokio::sync::Mutex<()>>,
    /// Numbers each final-reply speaker, so each speaks only the held replies its
    /// own replies made due.
    speakers: std::sync::atomic::AtomicU64,
    /// The turn replies being spoken. Releasing or stopping their session ends them.
    turns: Mutex<JoinSet<()>>,
}

impl AttachedSpeech {
    /// Create an observer with a lazy speech factory, called with the session and
    /// reply IDs and the reply's audio sink, and the listeners' transport. A default
    /// observer has no speech service and reports mode off.
    pub fn new(
        speech: impl Fn(&str, &str, Box<dyn ReplyAudio>) -> Option<Box<dyn ReplySpeech>>
        + Send
        + Sync
        + 'static,
        wire: impl ListenerWire + Send + 'static,
    ) -> Self {
        Self {
            speech: Some(Box::new(speech)),
            listeners: Arc::new(Mutex::new(Listeners {
                streams: ListenerStreams::default(),
                wire: Box::new(wire),
                replies: HashMap::new(),
            })),
            ..Self::default()
        }
    }

    /// Focus a verified connection on the session its owner admitted.
    pub fn focus(&self, connection: WsConnectionId, session_id: Option<&str>) {
        lock(&self.listeners).streams.bind(connection, session_id);
    }

    /// Turn a connection's speech on or off, focusing an unfocused connection on
    /// `session_id` first. Off returns once no audio follows for that connection;
    /// a session left with no listener has its speech retired.
    pub async fn set_speech(&self, connection: WsConnectionId, session_id: &str, enabled: bool) {
        let unheard = {
            let mut listeners = lock(&self.listeners);
            let streams = &mut listeners.streams;
            if streams.listener(connection).is_none() {
                streams.bind(connection, Some(session_id));
            }
            let heard = streams.session(connection).map(str::to_owned);
            streams.set_enabled(connection, enabled);
            heard.filter(|session| !enabled && !streams.is_spoken(session))
        };
        if let Some(session) = unheard {
            self.stop(&session).await;
        }
    }

    /// Pin or unpin a connection to the session it hears.
    pub fn set_pinned(&self, connection: WsConnectionId, pinned: bool) {
        lock(&self.listeners).streams.set_pinned(connection, pinned);
    }

    /// Accept the transport's write receipt for one pair.
    pub fn written(&self, receipt: FrameReceipt) {
        lock(&self.listeners).streams.written(receipt);
    }

    /// Retire a closed connection's listener. Returns the session it heard when
    /// that session lost its last listener, after retiring the session's speech.
    pub async fn disconnect(&self, connection: WsConnectionId) -> Option<String> {
        let unheard = {
            let mut listeners = lock(&self.listeners);
            let streams = &mut listeners.streams;
            let session = streams.session(connection).map(str::to_owned);
            if let Some(listener) = streams.listener(connection) {
                streams.retire(listener);
            }
            session.filter(|session| !streams.is_spoken(session))
        };
        let session = unheard?;
        self.stop(&session).await;
        Some(session)
    }

    /// Speak a completed turn's final reply to the listeners of its session, then
    /// any held replies that became due. Nothing is synthesized for a session no
    /// listener hears. A speech failure is best effort and returned.
    pub async fn speak_final_reply(
        &self,
        session_id: &str,
        reply_id: &str,
        text: &str,
    ) -> Result<(), VoiceError> {
        if self.speech.is_none() {
            return Ok(());
        }
        let session = self.session(session_id);
        self.speak_reply(&session, session_id, session_id, reply_id, text)
            .await
    }

    /// Speak a reply under the session entry its caller took, so a release since
    /// then keeps it silent.
    async fn speak_reply(
        &self,
        session: &SessionSpeech,
        session_id: &str,
        conversation_id: &str,
        reply_id: &str,
        text: &str,
    ) -> Result<(), VoiceError> {
        let Some(factory) = self.speech.as_deref() else {
            return Ok(());
        };
        let origin = 1 + self
            .speakers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let unspoken = AbandonDue(Some((&self.listeners, origin)));
        let result = {
            let _speaking = session.speaking.lock().await;
            if session.released.is_cancelled() {
                Ok(())
            } else {
                let reply = lock(&self.listeners)
                    .streams
                    .begin_reply(session_id, conversation_id, reply_id, text)
                    .with_origin(origin);
                self.speak(factory, session, self.audio(reply), text).await
            }
        };
        self.speak_due(factory, origin).await;
        unspoken.disarm();
        result
    }

    /// Queue a completed web chat reply for the listeners on its session.
    pub fn queue_chat_reply(
        self: &Arc<Self>,
        session_id: &str,
        conversation_id: &str,
        reply_id: &str,
        text: &str,
    ) {
        let session = {
            let listeners = lock(&self.listeners);
            if self.speech.is_none() || !listeners.streams.is_spoken(session_id) {
                return;
            }
            self.session(session_id)
        };
        self.schedule_reply(
            session,
            session_id,
            conversation_id,
            TurnReply {
                id: reply_id.to_owned(),
                text: text.to_owned(),
            },
        );
    }

    /// Cancel the session's current reply for every listener and drop replies held
    /// for it. Listeners keep their settings. Returns once the speech is retired.
    pub async fn stop(&self, session_id: &str) {
        let cancelling = Arc::clone(&self.cancelling).lock_owned().await;
        self.forget_reply(session_id);
        lock(&self.listeners).streams.stop_session(session_id);
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(session_id)
            .map(|session| {
                session.released.cancel();
                let replacement = Arc::new(SessionSpeech {
                    speaking: Arc::clone(&session.speaking),
                    released: CancellationToken::new(),
                });
                std::mem::replace(session, replacement)
            });
        if let Some(old) = old {
            retire(cancelling, old).await;
        }
    }

    /// End a turn at its Stop: take its final reply and, once its transcript is
    /// flushed, speak it without holding up the caller.
    pub fn finish_turn(self: &Arc<Self>, session_id: &str, flushed: bool) {
        if !flushed {
            self.forget_reply(session_id);
            return;
        }
        if !lock(&self.listeners).replies.contains_key(session_id) {
            return;
        }
        // Taken before the reply: a release from here on cancels this entry, and an
        // earlier one has already dropped the reply.
        let session = self.session(session_id);
        let Some(reply) = lock(&self.listeners).replies.remove(session_id) else {
            return;
        };
        self.schedule_reply(session, session_id, session_id, reply);
    }

    fn schedule_reply(
        self: &Arc<Self>,
        session: Arc<SessionSpeech>,
        session_id: &str,
        conversation_id: &str,
        reply: TurnReply,
    ) {
        let voice = Arc::clone(self);
        let session_id = session_id.to_owned();
        let conversation_id = conversation_id.to_owned();
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        while turns.try_join_next().is_some() {}
        turns.spawn(async move {
            // Best effort: the turn has ended, whatever happens to its speech.
            let _ = voice
                .speak_reply(
                    &session,
                    &session_id,
                    &conversation_id,
                    &reply.id,
                    &reply.text,
                )
                .await;
        });
    }

    fn forget_reply(&self, session_id: &str) {
        lock(&self.listeners).replies.remove(session_id);
    }

    /// Release the resolved session's speech without waiting for retirement.
    /// Callers that announce idle afterwards use [`Self::disable`].
    pub fn release(&self, session_id: &str) {
        self.forget_reply(session_id);
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
        lock(&self.listeners).streams.stop_session(session_id);
        if let Some(old) = old {
            old.released.cancel();
        }
    }

    /// Release the resolved session's speech after its owner clears, deletes or
    /// detaches it, and return once that speech is retired, so no audio follows.
    pub async fn disable(&self, session_id: &str) {
        let cancelling = Arc::clone(&self.cancelling).lock_owned().await;
        self.forget_reply(session_id);
        let old = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
        lock(&self.listeners).streams.stop_session(session_id);
        if let Some(old) = old {
            old.released.cancel();
            retire(cancelling, old).await;
        }
    }

    /// Release every session's speech during Voice deactivation.
    pub fn drain(&self) {
        lock(&self.listeners).replies.clear();
        let retired =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(PoisonError::into_inner));
        lock(&self.listeners).streams.stop_all();
        for session in retired.into_values() {
            session.released.cancel();
        }
    }

    fn session(&self, session_id: &str) -> Arc<SessionSpeech> {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = sessions.get(session_id) {
            return Arc::clone(session);
        }
        let session = Arc::new(SessionSpeech::default());
        sessions.insert(session_id.to_owned(), Arc::clone(&session));
        session
    }

    /// Speak one reply to its selected listeners until it ends or the session's
    /// speech is released. Dropping the speech drops its audio, which ends the
    /// reply for listeners that remain.
    async fn speak(
        &self,
        factory: &SpeechFactory,
        session: &SessionSpeech,
        audio: ListenerAudio,
        text: &str,
    ) -> Result<(), VoiceError> {
        if audio.reply.is_empty() {
            return Ok(());
        }
        let session_id = audio.reply.session_id().to_owned();
        let reply_id = audio.reply.reply_id().to_owned();
        let Some(mut speech) = factory(&session_id, &reply_id, Box::new(audio)) else {
            return Ok(());
        };
        speech
            .feed(text)
            .map_err(|_| VoiceError::Failed("feed".into()))?;
        tokio::select! {
            biased;
            () = session.released.cancelled() => Ok(()),
            result = speech.flush() => result.map_err(|_| VoiceError::Failed("flush".into())),
        }
    }

    /// The audio sink of a reply. Dropping it unspoken ends the reply for its
    /// listeners, so none stays marked as speaking.
    fn audio(&self, reply: ReplyListeners) -> ListenerAudio {
        ListenerAudio {
            listeners: Arc::clone(&self.listeners),
            reply,
        }
    }

    /// Speak each held reply whose listener has finished moving, to it alone.
    async fn speak_due(&self, factory: &SpeechFactory, origin: u64) {
        loop {
            let due: Vec<_> = lock(&self.listeners)
                .streams
                .take_due_from(origin)
                .into_iter()
                .map(|due| (self.audio(due.listeners), due.text))
                .collect();
            if due.is_empty() {
                return;
            }
            for (audio, text) in due {
                let session = self.session(audio.reply.session_id());
                let _speaking = session.speaking.lock().await;
                if session.released.is_cancelled() {
                    continue;
                }
                // Best effort, as for the reply that made it due.
                let _ = self.speak(factory, &session, audio, &text).await;
            }
        }
    }
}

impl AttachedVoice for AttachedSpeech {
    fn is_voice_mode(&self, session_id: &str) -> bool {
        self.speech.is_some() && lock(&self.listeners).streams.is_spoken(session_id)
    }

    /// Remember a completed assistant message's last text while a listener hears the
    /// session. Nothing is spoken here: [`AttachedSpeech::finish_turn`] speaks it
    /// once its turn ends. A user message starts a new turn and drops it.
    fn feed_attached_session<'a>(
        &'a self,
        session_id: &'a str,
        message: &'a Map<String, Value>,
        complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>> {
        let reply = match message.get("role").and_then(Value::as_str) {
            Some("user") => None,
            Some("assistant") if complete => turn_reply(message),
            _ => return Box::pin(async { Ok(()) }),
        };
        let mut listeners = lock(&self.listeners);
        match reply {
            Some(reply) if self.speech.is_some() => {
                listeners.replies.insert(session_id.to_owned(), reply);
            }
            _ => {
                listeners.replies.remove(session_id);
            }
        }
        Box::pin(async { Ok(()) })
    }
}

/// The final reply of a rendered assistant message. The message holds the whole turn,
/// so only its last text block counts.
fn turn_reply(message: &Map<String, Value>) -> Option<TurnReply> {
    let text = message
        .get("content_blocks")?
        .as_array()?
        .iter()
        .rev()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("content")?.as_str())
        .find(|text| !text.trim().is_empty())?;
    Some(TurnReply {
        id: message.get("id")?.as_str()?.to_owned(),
        text: text.to_owned(),
    })
}

/// Abandons a speaker's own due replies when it is dropped before speaking them:
/// silence is chosen over a later, stale replay. Other speakers' are untouched.
struct AbandonDue<'a>(Option<(&'a Shared, u64)>);

impl AbandonDue<'_> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbandonDue<'_> {
    fn drop(&mut self) {
        if let Some((listeners, origin)) = self.0 {
            let mut listeners = lock(listeners);
            for mut due in listeners.streams.take_due_from(origin) {
                listeners.streams.abandon(&mut due.listeners);
            }
        }
    }
}

/// Retire a cancelled session's speech in its own task, which keeps the
/// cancellation lock until done. Dropping the caller can neither skip the
/// retirement nor let another cancellation return before it.
async fn retire(cancelling: tokio::sync::OwnedMutexGuard<()>, old: Arc<SessionSpeech>) {
    let retirement = tokio::spawn(async move {
        let _cancelling = cancelling;
        drop(old.speaking.lock().await);
    });
    let _ = retirement.await;
}
