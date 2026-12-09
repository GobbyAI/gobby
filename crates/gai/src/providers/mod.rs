//! The providers route family and the provider probes the capability registry reads.

pub mod health;
pub mod list;
pub mod version_gate;

use std::sync::Arc;

use axum::Router;
use axum::http::request::Parts;
use gobby_core::route_family::RouteFamily;

use crate::AiState;
use health::WebChatHealth;

/// The services the providers routes read.
#[expect(dead_code, reason = "no providers route is mounted yet")]
struct ProvidersServices {
    health: Arc<dyn WebChatHealth>,
    ai: Arc<AiState>,
}

/// The `providers` family. It owns `/api/providers`, mounts no route and claims no request,
/// so the front door proxies every request under it to Python, with or without services.
pub struct ProvidersFamily {
    #[expect(dead_code, reason = "no providers route is mounted yet")]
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
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}

/// The `providers` family the front door registers.
pub static PROVIDERS: ProvidersFamily = ProvidersFamily::dormant();
