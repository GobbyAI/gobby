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
    /// Observing never starts speech, so streamed and intermediate messages are
    /// not spoken. The owner may speak only a turn's final reply, through its
    /// own entry, to the listeners that enabled speech for that session.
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
