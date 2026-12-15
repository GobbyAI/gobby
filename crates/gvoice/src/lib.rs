//! The voice route family and its speech engines.
//!
//! The family proxies `/api/voice` by default. Native status uses shared admission
//! and reads the bound runtime snapshot.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, State};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::get;
use gobby_core::admission::grant::{GrantRequirement, RequiredCapability};
use gobby_core::admission::{BrowserScope, ObjectScope, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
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

const STATUS_PATH: &str = "/api/voice/status";
const GRANT_ROWS: &[GrantRequirement] = &[GrantRequirement {
    method: Method::GET,
    path: STATUS_PATH,
    effectful: false,
    required: RequiredCapability {
        name: "audio_transcribe",
        mode: None,
        operation: None,
    },
}];

/// The Voice route family.
pub struct VoiceFamily;

/// The `voice` family: the speech status and transcription routes under `/api/voice`.
pub static VOICE: VoiceFamily = VoiceFamily;

impl BrowserScope for VoiceFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (method == Method::GET && path == STATUS_PATH).then_some(ObjectScope::ProjectSelector)
    }
}

impl<S> RouteFamily<S> for VoiceFamily
where
    S: Clone + Send + Sync + 'static,
    Arc<FamilyContext>: FromRef<S>,
{
    fn name(&self) -> &'static str {
        "voice"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/voice"]
    }

    fn router(&self) -> Router<S> {
        Router::new().route(STATUS_PATH, get(status))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn claims(&self, parts: &Parts) -> bool {
        parts.method == Method::GET
            && parts.uri.path() == STATUS_PATH
            && parts.uri.query().is_none()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        GRANT_ROWS
    }
}

async fn status(State(context): State<Arc<FamilyContext>>) -> Response<Body> {
    let Some(snapshot) = context.extension::<VoiceStatusSnapshot>() else {
        return Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("voice_status_unavailable"),
        )
        .into_response();
    };
    let body = serde_json::json!({
        "enabled": snapshot.enabled,
        "stt_enabled": snapshot.stt_enabled,
        "tts_enabled": snapshot.tts_enabled,
    });
    let mut response = Response::new(Body::from(body.to_string()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert("x-gobby-served-by", HeaderValue::from_static("gdaemon"));
    response
}
