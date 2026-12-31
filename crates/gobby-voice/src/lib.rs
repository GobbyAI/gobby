//! The voice route family and its speech engines.
//!
//! The family proxies `/api/voice` by default. Native status uses shared admission
//! and reads the bound runtime snapshot.

use std::sync::Arc;

use axum::Router;
use axum::extract::FromRef;
use axum::http::Method;
use axum::http::request::Parts;
use axum::routing::{get, post};
use gobby_core::admission::grant::{GrantRequirement, RequiredCapability};
use gobby_core::admission::{Admission, BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::WsFamilyPorts;
use gobby_core::route_family::RouteFamily;

use crate::attached::AttachedSpeech;
use crate::ws::{VoiceWs, VoiceWsHostPort};

pub mod api;
pub mod attached;

pub mod audio_config;
mod compose;
pub mod crane;
pub mod engine;
mod http;
pub mod local_engine;
pub mod reply_speech;
pub mod stream;
pub mod stt;
pub mod text;
mod vocab;
pub mod ws;
pub mod ws_models;

pub use api::VoiceService;
pub use compose::VoiceSttProbe;
pub use gobby_core::voice::VoiceError;
pub use vocab::{bind_vocabulary_config, vocabulary_tools};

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
const TRANSCRIBE_PATH: &str = "/api/voice/transcribe";
const GRANT_ROWS: &[GrantRequirement] = &[
    GrantRequirement {
        method: Method::GET,
        path: STATUS_PATH,
        effectful: false,
        required: RequiredCapability {
            name: "audio_transcribe",
            mode: None,
            operation: None,
        },
    },
    GrantRequirement {
        method: Method::POST,
        path: TRANSCRIBE_PATH,
        effectful: true,
        required: RequiredCapability {
            name: "audio_transcribe",
            mode: Some("daemon"),
            operation: None,
        },
    },
];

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
        Router::new()
            .route(STATUS_PATH, get(http::status))
            .route(TRANSCRIBE_PATH, post(http::transcribe))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn claims(&self, parts: &Parts) -> bool {
        parts.method == Method::GET && parts.uri.path() == STATUS_PATH
            || parts.method == Method::POST
                && parts.uri.path() == TRANSCRIBE_PATH
                && parts.extensions.get::<Admission>().is_some()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        GRANT_ROWS
    }

    fn websocket(&self, state: &S) -> WsFamilyPorts {
        let context = Arc::<FamilyContext>::from_ref(state);
        match (
            context.extension::<AttachedSpeech>(),
            context.extension::<VoiceWsHostPort>(),
        ) {
            (Some(attached), Some(host)) => {
                let service = context
                    .extension::<Arc<dyn stt::SttEngine>>()
                    .map(|engine| VoiceService::new(Some(Arc::clone(engine.as_ref())), None));
                Arc::new(
                    VoiceWs::new(host.0.clone(), attached, service)
                        .with_config(context.subscribe_config()),
                )
                .ports()
            }
            _ => WsFamilyPorts::default(),
        }
    }
}
