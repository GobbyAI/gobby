//! The dormant attached-session speech observer contract shared by families.

use serde_json::{Map, Value};

use crate::route_family::BoxFut;

/// Speech observation is scoped to an already admitted platform session.
/// The Voice owner alone holds the mode, message offsets and speech pipeline.
/// Consumers without an installed observer treat the mode as off and skip feed.
pub trait AttachedVoice: Send + Sync {
    /// Whether speech is enabled for the resolved platform session.
    /// An unavailable voice service reports `false`.
    fn is_voice_mode(&self, session_id: &str) -> bool;

    /// Observe a rendered session message, using the supplied session only.
    ///
    /// Mode off, no voice service, non-assistant roles and missing message IDs
    /// or content are successful no-ops. The owner extracts message identity
    /// and content and tracks offsets and synchronization per session/message.
    /// With `complete` set, feed the remaining text and flush once, including
    /// completion-only messages. A completion feed or flush failure retires
    /// that reply and its offsets; a partial feed failure preserves the pipeline
    /// and its advanced offset.
    ///
    /// Speech failures are best effort: callers preserve text, broadcast and
    /// Stop results regardless of this observer's result.
    fn feed_attached_session<'a>(
        &'a self,
        session_id: &'a str,
        message: &'a Map<String, Value>,
        complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>>;
}

/// Failure of an attached-session speech observer, never of transcript handling.
#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    /// The observer seam is unavailable.
    #[error("voice observer seam unavailable")]
    SeamUnavailable,
    /// A sanitized failure reason; never include message or transcript content.
    #[error("voice observer failed: {0}")]
    Failed(String),
}
