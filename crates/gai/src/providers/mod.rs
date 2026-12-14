//! The providers route family and the provider probes the capability registry reads.

pub mod capabilities;
pub mod health;
pub mod list;
mod models;
pub mod usage;
pub mod version_gate;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response};
use axum::routing::get;
use gobby_core::route_family::RouteFamily;

use crate::AiState;
use health::WebChatHealth;

const LIST: &str = "/api/providers";
const MODELS: &str = "/api/providers/models";

/// The services the providers routes read.
#[derive(Clone)]
struct ProvidersServices {
    health: Arc<dyn WebChatHealth>,
    ai: Arc<AiState>,
}

/// The `providers` family. It owns `/api/providers`. Without services it mounts no route
/// and claims no request, so the front door proxies every request under it to Python.
/// With services it serves the provider list and model catalog.
pub struct ProvidersFamily {
    services: Option<ProvidersServices>,
}

impl ProvidersFamily {
    const fn dormant() -> Self {
        Self { services: None }
    }

    /// A family that reads `health` for web chat availability and `ai` for the registry.
    pub fn with_services(health: Arc<dyn WebChatHealth>, ai: Arc<AiState>) -> Self {
        Self {
            services: Some(ProvidersServices { health, ai }),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for ProvidersFamily {
    fn name(&self) -> &'static str {
        "providers"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/providers"]
    }

    fn router(&self) -> Router<S> {
        let Some(services) = self.services.clone() else {
            return Router::new();
        };
        let list_services = services.clone();
        Router::new()
            .route(
                LIST,
                get(move || {
                    let services = list_services.clone();
                    async move {
                        let body = list::provider_list_data(&services.ai, &*services.health).await;
                        json_response(&body)
                    }
                }),
            )
            .route(
                MODELS,
                get(move || {
                    let services = services.clone();
                    async move {
                        let body = models::data(&services.ai, &*services.health).await;
                        json_response(&body)
                    }
                }),
            )
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.services.is_some()
            && parts.method == Method::GET
            && matches!(parts.uri.path(), LIST | MODELS)
    }
}

fn json_response(body: &serde_json::Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// The `providers` family the front door registers.
pub static PROVIDERS: ProvidersFamily = ProvidersFamily::dormant();
