//! Pure route-family ownership and positive provider health fixture contracts.

use std::sync::Arc;

use axum::http::Request;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::{PROVIDERS, ProvidersFamily};
use gobby_core::route_family::RouteFamily;
use serde_json::json;

use super::registry::{FixtureHost, state};

struct HealthyFixture;

impl WebChatHealth for HealthyFixture {
    fn health(&self, _provider: &str) -> ProviderHealth {
        ProviderHealth {
            available: true,
            startup_error: None,
        }
    }
}

fn claims(family: &ProvidersFamily, uri: &str) -> bool {
    let (parts, ()) = Request::get(uri).body(()).unwrap().into_parts();
    RouteFamily::<()>::claims(family, &parts)
}

#[test]
fn web_chat_health_seam_contract() {
    for uri in [
        "/api/providers",
        "/api/providers/models",
        "/api/providers/agy/usage",
    ] {
        assert!(!claims(&PROVIDERS, uri), "no health source: {uri}");
    }
    let family = ProvidersFamily::with_services(
        Arc::new(HealthyFixture),
        state(json!({}), Arc::new(FixtureHost::default())),
    );
    assert!(
        claims(&family, "/api/providers"),
        "a configured health source enables the provider list route"
    );
}
