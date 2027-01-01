//! The transcript mirror effects the message processor calls. Dormant: an owner binds
//! the seam later; until then [`Unbound`] answers every call with
//! [`MirrorError::SeamUnavailable`].
//!
//! Each op keeps Python's call shape: `CommunicationsManager.mirror_session_message`,
//! `retry_transcript_deliveries`, `transcript_mirror_start_offset` and
//! `get_transcript_delivery` (communications/manager.py:252-261,339-363), and
//! `hold_transcript_message` (communications/transcript_order.py:18).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::TimeDelta;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

/// Why a mirror effect or observation did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MirrorError {
    /// No owner is bound to the seam.
    #[error("transcript mirror seam unavailable")]
    SeamUnavailable,
    /// The owner's queue had no free place, so nothing was sent to it.
    #[error("transcript mirror refused: queue_full")]
    QueueFull,
    /// The bound owner refused or failed the effect; the text carries no transcript content.
    #[error("transcript mirror failed: {0}")]
    Failed(String),
    /// The owner read the message's stored row and will never take the message: the row belongs
    /// to another session or key.
    #[error("transcript mirror refused the message")]
    Refused,
}

impl MirrorError {
    /// Whether the owner gave no answer of its own, so the same call may succeed later.
    pub(crate) fn is_unreached(&self) -> bool {
        matches!(self, Self::SeamUnavailable | Self::QueueFull)
    }

    /// The name warnings carry in place of the error text.
    pub(crate) fn class(&self) -> &'static str {
        match self {
            Self::SeamUnavailable => "seam_unavailable",
            Self::QueueFull => "queue_full",
            Self::Failed(_) => "failed",
            Self::Refused => "refused",
        }
    }
}

/// How long the mirror calls of one pass have waited together for a place in their
/// owner's queue. An owner that waits reads it before a wait and adds to it after.
#[derive(Debug, Clone, Default)]
pub struct PassWaits(Arc<AtomicU64>);

tokio::task_local! {
    static PASS_WAITS: PassWaits;
}

impl PassWaits {
    /// The waits of the pass that makes the current call; none yet outside a pass.
    pub fn current() -> Self {
        PASS_WAITS.try_with(Self::clone).unwrap_or_default()
    }

    pub fn spent(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    /// Adds a wait, rounded up so that many short ones still count.
    pub fn add(&self, waited: Duration) {
        let millis = u64::try_from(waited.as_micros().div_ceil(1000)).unwrap_or(u64::MAX);
        self.0.fetch_add(millis, Ordering::Relaxed);
    }

    pub(crate) fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    /// Runs `calls` as part of the pass these waits belong to.
    pub async fn scope<T>(&self, calls: impl Future<Output = T>) -> T {
        PASS_WAITS.scope(self.clone(), calls).await
    }
}

/// A mirror effect or observation.
pub type Effect<'a, T> = BoxFut<'a, Result<T, MirrorError>>;

/// Where a session's present attachment to a chat begins in its transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorStart {
    /// The transcript's size when the session was attached.
    pub offset: u64,
    /// The attachment is older than sent messages are kept, so a reply from its first days could
    /// be sent again.
    pub expired: bool,
    /// How long sent messages are kept. A reply that could not be handed over for that long is
    /// given up, because the replies after it could be sent again.
    pub kept_for: TimeDelta,
}

/// The mirror owner's effects, in Python's call shape. A replayed delivery is a no-op.
pub trait TranscriptMirror: Send + Sync {
    fn mirror_session_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()>;

    fn retry_transcript_deliveries<'a>(&'a self, session_id: &'a str) -> Effect<'a, ()>;

    /// The start of the session's attachment, or `None` without a known one.
    fn transcript_mirror_start_offset<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Effect<'a, Option<MirrorStart>>;

    /// How long sent messages are kept, for replies that wait while the session has no known
    /// attachment. `None` keeps them waiting.
    fn kept_for(&self) -> Option<TimeDelta> {
        None
    }

    fn hold_transcript_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()>;

    /// Whether the reply already has its delivery row: `get_transcript_delivery`
    /// (communications/manager.py:252), keyed by `transcript_delivery_id`
    /// (communications/outbound.py:32).
    fn get_transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Effect<'a, bool>;
}

/// The seam before an owner binds it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unbound;

pub(crate) fn unavailable<'a, T: Send + 'a>() -> Effect<'a, T> {
    Box::pin(async { Err(MirrorError::SeamUnavailable) })
}

impl TranscriptMirror for Unbound {
    fn mirror_session_message<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _content: &'a str,
        _metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()> {
        unavailable()
    }

    fn retry_transcript_deliveries<'a>(&'a self, _session_id: &'a str) -> Effect<'a, ()> {
        unavailable()
    }

    fn transcript_mirror_start_offset<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> Effect<'a, Option<MirrorStart>> {
        unavailable()
    }

    fn hold_transcript_message<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _content: &'a str,
        _metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()> {
        unavailable()
    }

    fn get_transcript_delivery<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> Effect<'a, bool> {
        unavailable()
    }
}
