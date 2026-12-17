//! Dormant attached-session speech observation.

use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use serde_json::{Map, Value};

/// Speech for one reply, created only when a session has text to speak.
pub trait ReplySpeech: Send {
    /// Feed the new part of a reply.
    fn feed(&mut self, text: &str) -> Result<(), VoiceError>;

    /// Finish speaking the reply.
    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>>;
}

/// Owns admitted sessions' modes and speech replies.
pub struct AttachedSpeech;

impl AttachedSpeech {
    /// Create an observer with a lazy speech factory.
    pub fn new(
        _speech: impl Fn(&str) -> Option<Box<dyn ReplySpeech>> + Send + Sync + 'static,
    ) -> Self {
        Self
    }

    /// Set the mode for an already resolved session.
    pub fn set_mode(&self, _session_id: &str, _enabled: bool) {}

    /// Cancel speech and forget its offsets for the resolved session.
    pub async fn stop(&self, _session_id: &str) {}

    /// Release the resolved session and its speech state.
    pub fn release(&self, _session_id: &str) {}
}

impl AttachedVoice for AttachedSpeech {
    fn is_voice_mode(&self, _session_id: &str) -> bool {
        false
    }

    fn feed_attached_session<'a>(
        &'a self,
        _session_id: &'a str,
        _message: &'a Map<String, Value>,
        _complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>> {
        Box::pin(async { Ok(()) })
    }
}
