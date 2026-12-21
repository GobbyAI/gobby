//! Dormant listener-side delivery for attached speech.
//!
//! Each verified connection holds one subscription: the session it hears, whether
//! speech is on (off until the listener turns it on), and whether it is pinned.
//! Focus moves an unpinned listener. A move asked for during a reply waits for
//! that reply's terminal outcome; meanwhile the newest reply of the target
//! session is held and becomes due once the move applies. Nothing older is kept.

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
    /// The speaker that owns this reply; replies it makes due inherit it.
    origin: u64,
}

impl ReplyListeners {
    /// Mark the speaker that owns this reply and any reply it makes due.
    pub(crate) fn with_origin(mut self, origin: u64) -> Self {
        self.origin = origin;
        self
    }

    /// Whether no listener takes this reply, so it needs no synthesis.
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

/// A held reply whose listener has finished moving to its session.
pub struct DueReply {
    /// The moved listener alone.
    pub listeners: ReplyListeners,
    /// The reply's final text.
    pub text: String,
}

struct Held {
    conversation_id: String,
    reply_id: String,
    text: String,
}

struct Subscription {
    listener: Listener,
    session_id: String,
    pending: Option<FrameReceipt>,
    enabled: bool,
    pinned: bool,
    speaking: bool,
    moving_to: Option<String>,
    held: Option<Held>,
}

/// Listener generations and outstanding frame receipts.
#[derive(Default)]
pub struct ListenerStreams {
    subscriptions: HashMap<WsConnectionId, Subscription>,
    due: Vec<DueReply>,
    last_sequence: u64,
}

impl ListenerStreams {
    /// Focus a verified connection on the session resolved by the admission owner.
    /// Passing no admitted session changes nothing. A new subscription starts with
    /// speech off. A pinned listener ignores focus; a speaking one moves once its
    /// reply ends. Returns the connection's current listener.
    pub fn bind(
        &mut self,
        connection: WsConnectionId,
        admitted_session: Option<&str>,
    ) -> Option<Listener> {
        let session_id = admitted_session.filter(|id| !id.trim().is_empty())?;
        if let Some(subscription) = self.subscriptions.get_mut(&connection) {
            if subscription.pinned {
                return Some(subscription.listener);
            }
            if subscription.speaking {
                // A second focus change drops whatever the first one held.
                subscription.held = None;
                subscription.moving_to =
                    (subscription.session_id != session_id).then(|| session_id.to_owned());
                return Some(subscription.listener);
            }
            if subscription.session_id == session_id {
                return Some(subscription.listener);
            }
        }
        let generation = self.next_sequence()?;
        let subscription = self
            .subscriptions
            .entry(connection)
            .or_insert_with(|| Subscription {
                listener: Listener {
                    connection,
                    generation,
                },
                session_id: String::new(),
                pending: None,
                enabled: false,
                pinned: false,
                speaking: false,
                moving_to: None,
                held: None,
            });
        subscription.listener.generation = generation;
        subscription.session_id = session_id.into();
        subscription.pending = None;
        Some(subscription.listener)
    }

    /// Turn the connection's speech on or off. Off leaves any current reply at
    /// once, applies a pending move and drops a held reply. Returns whether the
    /// connection has a subscription.
    pub fn set_enabled(&mut self, connection: WsConnectionId, enabled: bool) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(&connection) else {
            return false;
        };
        subscription.enabled = enabled;
        if !enabled {
            subscription.held = None;
            if subscription.speaking {
                self.end(connection, true, 0);
            }
        }
        true
    }

    /// Pin or unpin the connection to its current session. A pin drops a pending
    /// move and its held reply. Returns whether the connection has a subscription.
    pub fn set_pinned(&mut self, connection: WsConnectionId, pinned: bool) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(&connection) else {
            return false;
        };
        subscription.pinned = pinned;
        if pinned {
            subscription.moving_to = None;
            subscription.held = None;
        }
        true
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

    /// Whether a listener with speech on hears `session_id` or is moving to it.
    pub fn is_spoken(&self, session_id: &str) -> bool {
        self.subscriptions.values().any(|subscription| {
            subscription.enabled
                && (subscription.session_id == session_id
                    || subscription.moving_to.as_deref() == Some(session_id))
        })
    }

    /// Retire this generation on disconnect.
    pub fn retire(&mut self, listener: Listener) {
        if self.is_current(listener) {
            self.subscriptions.remove(&listener.connection);
        }
    }

    /// Capture the listener set once for a reply in the admitted session. A listener
    /// already speaking is left out. A listener moving to this session holds the
    /// reply, replacing any older one, until its move applies.
    pub fn begin_reply(
        &mut self,
        session_id: &str,
        conversation_id: &str,
        reply_id: &str,
        text: &str,
    ) -> ReplyListeners {
        let mut listeners = Vec::new();
        for subscription in self.subscriptions.values_mut() {
            if !subscription.enabled {
                continue;
            }
            if subscription.speaking {
                if subscription.moving_to.as_deref() == Some(session_id) {
                    subscription.held = Some(Held {
                        conversation_id: conversation_id.into(),
                        reply_id: reply_id.into(),
                        text: text.into(),
                    });
                }
            } else if subscription.session_id == session_id {
                subscription.speaking = true;
                listeners.push(subscription.listener);
            }
        }
        ReplyListeners {
            session_id: session_id.into(),
            conversation_id: conversation_id.into(),
            reply_id: reply_id.into(),
            listeners,
            chunk_index: 0,
            origin: 0,
        }
    }

    /// Offer the next PCM chunk to each eligible listener.
    pub fn push(
        &mut self,
        reply: &mut ReplyListeners,
        sample_rate: u32,
        pcm: &[u8],
        wire: &mut (impl ListenerWire + ?Sized),
    ) {
        if reply.listeners.is_empty() {
            return;
        }
        let Some(sequence) = self.next_sequence() else {
            self.finish(reply, ListenerOutcome::Failed, wire);
            return;
        };
        let mut left = Vec::new();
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
            left.push((listener, outcome));
            false
        });
        for (listener, outcome) in left {
            // The listener leaves this reply only; a new generation rejects late
            // receipts and keeps its speech, pin and pending move.
            self.end(listener.connection, true, reply.origin);
            wire.finish(listener, &reply.reply_id, outcome);
        }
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

    /// End the reply once for each remaining listener and apply pending moves.
    pub fn finish(
        &mut self,
        reply: &mut ReplyListeners,
        outcome: ListenerOutcome,
        wire: &mut (impl ListenerWire + ?Sized),
    ) {
        for listener in std::mem::take(&mut reply.listeners) {
            if self.is_current(listener) {
                wire.finish(listener, &reply.reply_id, outcome);
                self.end(listener.connection, false, reply.origin);
            }
        }
    }

    /// End a reply whose speech was dropped, without a terminal frame.
    pub fn abandon(&mut self, reply: &mut ReplyListeners) {
        for listener in std::mem::take(&mut reply.listeners) {
            if self.is_current(listener) {
                self.end(listener.connection, false, reply.origin);
            }
        }
    }

    /// Drop every reply held or due for a session whose speech was stopped or
    /// released. Its listeners leave the dropped replies and keep their settings.
    pub fn stop_session(&mut self, session_id: &str) {
        self.drop_held(Some(session_id));
    }

    /// Drop every held and due reply, as when Voice deactivates.
    pub fn stop_all(&mut self) {
        self.drop_held(None);
    }

    fn drop_held(&mut self, session_id: Option<&str>) {
        let dropped = |target: &str| session_id.is_none_or(|session_id| session_id == target);
        for subscription in self.subscriptions.values_mut() {
            if subscription.moving_to.as_deref().is_some_and(dropped) {
                subscription.held = None;
            }
        }
        let (mut gone, kept) = std::mem::take(&mut self.due)
            .into_iter()
            .partition::<Vec<_>, _>(|due| dropped(&due.listeners.session_id));
        self.due = kept;
        for due in &mut gone {
            self.abandon(&mut due.listeners);
        }
    }

    /// Hand out held replies whose listeners finished moving, each once.
    pub fn take_due(&mut self) -> Vec<DueReply> {
        self.take_due_where(|_| true)
    }

    /// Hand out, each once, the due replies made by one speaker's replies.
    pub(crate) fn take_due_from(&mut self, origin: u64) -> Vec<DueReply> {
        self.take_due_where(|due| due.listeners.origin == origin)
    }

    fn take_due_where(&mut self, mine: impl Fn(&DueReply) -> bool) -> Vec<DueReply> {
        let (mut taken, kept) = std::mem::take(&mut self.due)
            .into_iter()
            .partition::<Vec<_>, _>(|due| mine(due));
        self.due = kept;
        taken.retain(|due| due.listeners.listeners.iter().any(|&l| self.is_current(l)));
        taken
    }

    /// The listener leaves its reply. A move or `renew` takes a new generation,
    /// which retires any pair still in flight; a held reply then becomes due,
    /// owned by the reply's speaker (`origin`).
    fn end(&mut self, connection: WsConnectionId, renew: bool, origin: u64) {
        let renew = renew
            || self
                .subscriptions
                .get(&connection)
                .is_some_and(|subscription| subscription.moving_to.is_some());
        let generation = if renew { self.next_sequence() } else { None };
        let Some(subscription) = self.subscriptions.get_mut(&connection) else {
            return;
        };
        subscription.speaking = false;
        if renew {
            let Some(generation) = generation else {
                self.subscriptions.remove(&connection);
                return;
            };
            subscription.listener.generation = generation;
            subscription.pending = None;
        }
        let Some(session_id) = subscription.moving_to.take() else {
            return;
        };
        subscription.session_id.clone_from(&session_id);
        if let Some(held) = subscription.held.take() {
            subscription.speaking = true;
            self.due.push(DueReply {
                listeners: ReplyListeners {
                    session_id,
                    conversation_id: held.conversation_id,
                    reply_id: held.reply_id,
                    listeners: vec![subscription.listener],
                    chunk_index: 0,
                    origin,
                },
                text: held.text,
            });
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
