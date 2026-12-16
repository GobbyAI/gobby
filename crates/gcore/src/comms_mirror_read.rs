//! The communications reads the transcript mirror consumes. Dormant: an owner binds the
//! seam later; until then [`Unbound`] answers every call with
//! [`CommsReadError::SeamUnavailable`].
//!
//! Each read keeps Python's call shape: `CommunicationsManager.has_transcript_mirror_attachment`
//! and `get_transcript_delivery` (communications/manager.py:252-254,330-337). Both are scoped
//! to the one session named by the caller: neither answers about another session's
//! attachments or rows.

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::route_family::BoxFut;

/// Why a communications read did not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommsReadError {
    /// No owner is bound to the seam.
    #[error("communications mirror read unavailable")]
    SeamUnavailable,
    /// The bound owner failed the read; the text carries no message content.
    #[error("communications mirror read failed: {0}")]
    Failed(String),
}

/// A communications read.
pub type Read<'a, T> = BoxFut<'a, Result<T, CommsReadError>>;

/// One persisted outbound transcript delivery (a `comms_messages` row), with the fields
/// of Python's `CommsMessage` that the mirror reconciles against. Values are verbatim.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptDelivery {
    /// The deterministic delivery id: UUIDv5 in the URL namespace of
    /// `gobby:transcript:<session_id>:<message_id>` (communications/outbound.py:32-34).
    pub id: Uuid,
    /// The internal `comms_channels.id` the delivery belongs to.
    pub channel_id: String,
    /// The session the delivery mirrors; always the session the read named.
    pub session_id: String,
    /// The persisted delivery status (`pending`, `sent`, `failed`, ...).
    pub status: String,
    /// The persisted error. A block held behind an undelivered earlier block of its turn is
    /// `failed` with Python's fixed held error (communications/transcript_order.py:18-62).
    pub error: Option<String>,
    /// The persisted metadata, including `transcript_message_id`, `transcript_turn_id`,
    /// `transcript_block_index`, `transcript_delivery_attempt` (0 for a held block),
    /// `transcript_lease_until` and `transcript_retry_at`.
    pub metadata: Map<String, Value>,
}

/// The communications reads the transcript mirror consumes, scoped to one session.
pub trait CommsMirrorRead: Send + Sync {
    /// Whether any enabled Telegram channel holds a live attachment for this session that
    /// can receive its transcript text. Only the named session's own attachments count.
    fn has_transcript_mirror_attachment<'a>(&'a self, session_id: &'a str) -> Read<'a, bool>;

    /// The delivery recorded for one transcript block, or `None` when none is recorded.
    /// `message_id` is the block key as the processor writes it: the turn's message id for
    /// its last block and `<message id>#<index>` for each earlier block
    /// (sessions/processor_stats.py:120-123). A row whose session differs from
    /// `session_id` reads as `None`.
    fn transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>>;
}

/// The seam before an owner binds it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unbound;

fn unavailable<'a, T: Send + 'a>() -> Read<'a, T> {
    Box::pin(async { Err(CommsReadError::SeamUnavailable) })
}

impl CommsMirrorRead for Unbound {
    fn has_transcript_mirror_attachment<'a>(&'a self, _session_id: &'a str) -> Read<'a, bool> {
        unavailable()
    }

    fn transcript_delivery<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        unavailable()
    }
}
