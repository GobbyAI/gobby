//! Dormant listener-side delivery for attached speech.

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};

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
    /// The previous pair had not been written when the next pair arrived.
    FellBehind,
}

/// Nonblocking delivery to a verified listener. The transport owns socket writes.
pub trait ListenerWire {
    /// Enqueue metadata followed by PCM and arrange a callback after both writes.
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
    _private: (),
}

/// Listener generations and outstanding frame receipts.
#[derive(Default)]
pub struct ListenerStreams {
    _private: (),
}

impl ListenerStreams {
    /// Bind a verified connection to its admitted session, if one was resolved.
    pub fn bind(
        &mut self,
        connection: WsConnectionId,
        admitted_session: Option<&str>,
    ) -> Option<Listener> {
        admitted_session.map(|_| Listener {
            connection,
            generation: 0,
        })
    }

    /// Retire this generation on stop, focus loss, or disconnect.
    pub fn retire(&mut self, _listener: Listener) {}

    /// Capture the listener set once for a reply in the admitted session.
    pub fn begin_reply(
        &self,
        _session_id: &str,
        _conversation_id: &str,
        _reply_id: &str,
    ) -> ReplyListeners {
        ReplyListeners { _private: () }
    }

    /// Offer the next PCM chunk to each eligible listener.
    pub fn push(
        &mut self,
        _reply: &mut ReplyListeners,
        _sample_rate: u32,
        _pcm: &[u8],
        _wire: &mut impl ListenerWire,
    ) {
    }

    /// Accept the write receipt for a complete pair.
    pub fn written(&mut self, _receipt: FrameReceipt) {}

    /// End the reply once for each remaining listener.
    pub fn finish(
        &mut self,
        _reply: &mut ReplyListeners,
        _outcome: ListenerOutcome,
        _wire: &mut impl ListenerWire,
    ) {
    }
}
