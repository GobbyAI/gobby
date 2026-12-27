//! The providers route family and the provider probes the capability registry reads.

pub mod capabilities;
pub(crate) mod endpoint_composition;
pub mod endpoint_health;
pub mod endpoint_rows;
pub mod health;
pub mod list;
pub mod model_metadata;
mod models;
pub mod usage;
mod usage_route;
pub mod version_gate;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Path;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response};
use axum::routing::get;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::route_family::RouteFamily;

use crate::AiState;
use health::WebChatHealth;
use usage::{AgyUsage, UsageService};

const LIST: &str = "/api/providers";
const MODELS: &str = "/api/providers/models";

/// The services the providers routes read.
#[derive(Clone)]
struct ProvidersServices {
    health: Arc<dyn WebChatHealth>,
    ai: Arc<AiState>,
    usage: Option<Arc<UsageService>>,
}

/// The `providers` family. It owns `/api/providers`. Without services it mounts no route
/// and claims no request, so the front door proxies every request under it to Python.
/// With services it serves the provider list, model catalog and usage.
pub struct ProvidersFamily {
    services: Option<ProvidersServices>,
}

impl ProvidersFamily {
    const fn dormant() -> Self {
        Self { services: None }
    }

    /// A family that reads `health` for web chat availability, and `ai` for the registry and
    /// the usage reporters.
    pub fn with_services(health: Arc<dyn WebChatHealth>, ai: Arc<AiState>) -> Self {
        let usage = ai.provider_usage();
        Self {
            services: Some(ProvidersServices { health, ai, usage }),
        }
    }

    /// Mount the normal family with an isolated usage reporter and store fixture.
    #[cfg(feature = "test-seams")]
    pub fn with_test_usage_service(
        health: Arc<dyn WebChatHealth>,
        ai: Arc<AiState>,
        usage: Arc<UsageService>,
    ) -> Self {
        Self {
            services: Some(ProvidersServices {
                health,
                ai,
                usage: Some(usage),
            }),
        }
    }
}

impl AiState {
    /// Share provider capacity observations and in-flight refreshes with all transports.
    pub fn provider_usage(self: &Arc<Self>) -> Option<Arc<UsageService>> {
        let store = self.local_store()?;
        let mut cached = self
            .provider_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(usage) = cached.upgrade() {
            return Some(usage);
        }
        let agy = Arc::new(AgyUsage::new(Arc::clone(self)));
        let usage = Arc::new(
            UsageService::new(Arc::clone(&store.pool), &store.machine_id)
                .with_reporter("agy", Arc::<AgyUsage>::clone(&agy))
                .with_support("agy", agy),
        );
        // The reporter owns the AI state, so the cache must not own the service.
        *cached = Arc::downgrade(&usage);
        Some(usage)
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
        let usage = services.usage.clone();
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
            .route(
                usage_route::PATH,
                get(move |Path(provider): Path<String>| {
                    let usage = usage.clone();
                    async move { usage_route::response(usage.as_ref(), &provider).await }
                }),
            )
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.services.is_some()
            && parts.method == Method::GET
            && (matches!(parts.uri.path(), LIST | MODELS) || usage_route::matches(parts.uri.path()))
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }
}

/// A confined browser reads the provider list, the model catalog and a provider's usage on
/// GET: each is global or serving-machine data that names no project and takes no selector,
/// so the shared selector checks are its scope. Every other providers request stays refused
/// to a confined caller.
impl BrowserScope for ProvidersFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (method == Method::GET && (matches!(path, LIST | MODELS) || usage_route::matches(path)))
            .then_some(ObjectScope::ProjectSelector)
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
