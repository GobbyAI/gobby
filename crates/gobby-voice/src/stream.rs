//! Dormant listener-side delivery for attached speech.

use std::collections::HashMap;

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use serde_json::json;

/// A subscription generation for one verified connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Listener {
    connection: WsConnectionId,
    generation: u64,
}

impl Listener {
    /// The verified connection that owns this subscription.
    pub const fn connection(self) -> WsConnectionId {
        self.connection
    }

    /// The value carried by this listener's audio metadata.
    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// The receipt for one metadata/PCM pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameReceipt {
    listener: Listener,
    sequence: u64,
}

impl FrameReceipt {
    /// The subscription that owns this write.
    pub const fn listener(self) -> Listener {
        self.listener
    }
}

/// The terminal outcome for one listener's reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListenerOutcome {
    /// The reply finished.
    Finished,
    /// Speech could not finish.
    Failed,
    /// The previous pair had not been written. Report `Speech listener fell behind`.
    FellBehind,
}

/// Nonblocking delivery to a verified listener. The transport owns socket writes.
pub trait ListenerWire {
    /// Enqueue metadata followed by PCM and acknowledge only after both writes.
    /// On asynchronous write failure, retire the listener instead of acknowledging.
    fn send_audio(
        &mut self,
        receipt: FrameReceipt,
        frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused>;

    /// Report one terminal outcome for this listener and reply.
    fn finish(&mut self, listener: Listener, reply_id: &str, outcome: ListenerOutcome);
}

/// The listeners selected when a reply begins.
pub struct ReplyListeners {
    session_id: String,
    conversation_id: String,
    reply_id: String,
    listeners: Vec<Listener>,
    chunk_index: u64,
}

// RED 4805 stub: accessors only.
impl ReplyListeners {
    /// Whether no listener takes this reply.
    pub fn is_empty(&self) -> bool {
        self.listeners.is_empty()
    }

    /// The listeners still taking this reply.
    pub fn listeners(&self) -> &[Listener] {
        &self.listeners
    }

    /// The session the reply belongs to.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The reply's ID.
    pub fn reply_id(&self) -> &str {
        &self.reply_id
    }
}

/// RED 4805 stub: never produced.
pub struct DueReply {
    /// The moved listener alone.
    pub listeners: ReplyListeners,
    /// The reply's final text.
    pub text: String,
}

struct Subscription {
    listener: Listener,
    session_id: String,
    pending: Option<FrameReceipt>,
}

/// Listener generations and outstanding frame receipts.
#[derive(Default)]
pub struct ListenerStreams {
    subscriptions: HashMap<WsConnectionId, Subscription>,
    last_sequence: u64,
}

impl ListenerStreams {
    /// Bind a verified connection to the session resolved by the admission owner.
    /// Passing no admitted session does not create or replace a subscription.
    pub fn bind(
        &mut self,
        connection: WsConnectionId,
        admitted_session: Option<&str>,
    ) -> Option<Listener> {
        let session_id = admitted_session.filter(|id| !id.trim().is_empty())?;
        let listener = Listener {
            connection,
            generation: self.next_sequence()?,
        };
        self.subscriptions.insert(
            connection,
            Subscription {
                listener,
                session_id: session_id.into(),
                pending: None,
            },
        );
        Some(listener)
    }

    /// Retire this generation on stop, focus loss, or disconnect.
    pub fn retire(&mut self, listener: Listener) {
        if self.is_current(listener) {
            self.subscriptions.remove(&listener.connection);
        }
    }

    /// RED 4805 stub: speech is always on; nothing changes.
    pub fn set_enabled(&mut self, connection: WsConnectionId, _enabled: bool) -> bool {
        self.subscriptions.contains_key(&connection)
    }

    /// RED 4805 stub: pins are ignored.
    pub fn set_pinned(&mut self, connection: WsConnectionId, _pinned: bool) -> bool {
        self.subscriptions.contains_key(&connection)
    }

    /// The connection's current listener.
    pub fn listener(&self, connection: WsConnectionId) -> Option<Listener> {
        self.subscriptions
            .get(&connection)
            .map(|subscription| subscription.listener)
    }

    /// The session the connection hears now.
    pub fn session(&self, connection: WsConnectionId) -> Option<&str> {
        self.subscriptions
            .get(&connection)
            .map(|subscription| subscription.session_id.as_str())
    }

    /// RED 4805 stub: any bound listener hears its session.
    pub fn is_spoken(&self, session_id: &str) -> bool {
        self.subscriptions
            .values()
            .any(|subscription| subscription.session_id == session_id)
    }

    /// RED 4805 stub: ends nothing.
    pub fn abandon(&mut self, reply: &mut ReplyListeners) {
        reply.listeners.clear();
    }

    /// RED 4805 stub: nothing is held.
    pub fn stop_session(&mut self, _session_id: &str) {}

    /// RED 4805 stub: nothing is held.
    pub fn stop_all(&mut self) {}

    /// RED 4805 stub: nothing becomes due.
    pub fn take_due(&mut self) -> Vec<DueReply> {
        Vec::new()
    }

    /// Capture the listener set once for a reply in the admitted session.
    pub fn begin_reply(
        &mut self,
        session_id: &str,
        conversation_id: &str,
        reply_id: &str,
        _text: &str,
    ) -> ReplyListeners {
        let listeners = self
            .subscriptions
            .values()
            .filter(|subscription| subscription.session_id == session_id)
            .map(|subscription| subscription.listener)
            .collect();
        ReplyListeners {
            session_id: session_id.into(),
            conversation_id: conversation_id.into(),
            reply_id: reply_id.into(),
            listeners,
            chunk_index: 0,
        }
    }

    /// Offer the next PCM chunk to each eligible listener.
    pub fn push(
        &mut self,
        reply: &mut ReplyListeners,
        sample_rate: u32,
        pcm: &[u8],
        wire: &mut impl ListenerWire,
    ) {
        if reply.listeners.is_empty() {
            return;
        }
        let Some(sequence) = self.next_sequence() else {
            self.finish(reply, ListenerOutcome::Failed, wire);
            return;
        };
        reply.listeners.retain(|&listener| {
            let Some(subscription) = self.subscriptions.get_mut(&listener.connection) else {
                return false;
            };
            if subscription.listener != listener {
                return false;
            }
            let outcome = if subscription.pending.is_some() {
                ListenerOutcome::FellBehind
            } else {
                let receipt = FrameReceipt { listener, sequence };
                let metadata = json!({
                    "type": "tts_audio",
                    "conversation_id": reply.conversation_id,
                    "sample_rate": sample_rate,
                    "format": "pcm_s16le",
                    "chunk_index": reply.chunk_index,
                    "session_id": reply.session_id,
                    "reply_id": reply.reply_id,
                    "subscription_generation": listener.generation,
                });
                let frames = [
                    WsFrame::Text(metadata.to_string()),
                    WsFrame::Binary(pcm.to_vec()),
                ];
                subscription.pending = Some(receipt);
                if wire.send_audio(receipt, frames).is_ok() {
                    return true;
                }
                ListenerOutcome::Failed
            };
            self.retire(listener);
            wire.finish(listener, &reply.reply_id, outcome);
            false
        });
        reply.chunk_index += 1;
    }

    /// Check that a queued pair still belongs to the current subscription and write.
    pub fn is_pending(&self, receipt: FrameReceipt) -> bool {
        self.subscriptions
            .get(&receipt.listener.connection)
            .is_some_and(|subscription| subscription.pending == Some(receipt))
    }

    /// Accept the write receipt for a complete pair.
    pub fn written(&mut self, receipt: FrameReceipt) {
        if let Some(subscription) = self.subscriptions.get_mut(&receipt.listener.connection)
            && subscription.pending == Some(receipt)
        {
            subscription.pending = None;
        }
    }

    /// End the reply once for each remaining listener.
    pub fn finish(
        &mut self,
        reply: &mut ReplyListeners,
        outcome: ListenerOutcome,
        wire: &mut impl ListenerWire,
    ) {
        for listener in reply.listeners.drain(..) {
            if self.is_current(listener) {
                wire.finish(listener, &reply.reply_id, outcome);
            }
        }
    }

    fn is_current(&self, listener: Listener) -> bool {
        self.subscriptions
            .get(&listener.connection)
            .is_some_and(|subscription| subscription.listener == listener)
    }

    fn next_sequence(&mut self) -> Option<u64> {
        self.last_sequence = self.last_sequence.checked_add(1)?;
        Some(self.last_sequence)
    }
}
