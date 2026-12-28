//! Observes operator writes and relayed frames, without any effect on them.

use gobby_core::family::websocket::WsFrame;
use uuid::Uuid;

/// How one admitted operator write ended, as `terminal_write_outcome` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorWriteOutcome {
    Delivered,
    Refused {
        reason: String,
    },
    /// The bytes may have landed, in full or in part.
    Indeterminate {
        reason: String,
    },
}

/// Bound as an `Arc<dyn TerminalTurnObserver>` family extension. The relay calls it
/// inline, so an implementation must not block.
pub trait TerminalTurnObserver: Send + Sync {
    /// One admission completed. Replays and joined duplicates do not report again.
    /// The payload is the input text, or an empty string for paste.
    fn admitted_write(
        &self,
        _terminal_id: Uuid,
        _attachment_id: Uuid,
        _client_write_seq: u64,
        _payload: &str,
        _outcome: &OperatorWriteOutcome,
    ) {
    }

    /// The relay is about to send this frame of host output. Calls for one socket
    /// follow its send order.
    fn output_frame(&self, _terminal_id: Uuid, _attachment_id: Uuid, _frame: &WsFrame) {}

    /// Host output was lost before the next frame of this attachment.
    fn output_gap(&self, _terminal_id: Uuid, _attachment_id: Uuid) {}
}
