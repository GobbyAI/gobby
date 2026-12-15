//! The voice route family and its speech engines.
//!
//! The family owns `/api/voice` and stays dormant: it mounts no route, claims no request and
//! enables no claim row, so the front door proxies every voice request to Python unchanged
//! until the voice routes bind admission. The engines answer typed unavailable until their
//! adapters land.

use axum::Router;
use axum::http::request::Parts;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

pub mod crane;
pub mod engine;
pub mod stt;
pub mod text;

pub use gobby_core::voice::VoiceError;

/// Active Voice switches exposed by the runtime status snapshot.
pub struct VoiceStatusSnapshot {
    /// Whether Voice is enabled.
    pub enabled: bool,
    /// Whether speech-to-text is enabled in the active configuration.
    pub stt_enabled: bool,
    /// Whether text-to-speech is enabled in the active configuration.
    pub tts_enabled: bool,
}

/// The dormant voice route family.
pub struct VoiceFamily;

/// The `voice` family: the speech status and transcription routes under `/api/voice`.
pub static VOICE: VoiceFamily = VoiceFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for VoiceFamily {
    fn name(&self) -> &'static str {
        "voice"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/voice"]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn claim_enabled(&self, _state: &S) -> bool {
        false
    }
}
