//! Pure route-family ownership and positive provider health fixture contracts.

use std::sync::Arc;

use axum::http::Request;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::list::provider_list_data;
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

#[tokio::test]
async fn provider_list_matches_python() {
    let ai = state(
        json!({
            "ai.generation.endpoints.local.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.local.model": "fixture-model",
            "ai.generation.endpoints.responses.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.responses.model": "fixture-responses",
            "ai.generation.endpoints.responses.wire_api": "responses",
        }),
        Arc::new(FixtureHost::default()),
    );
    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["claude", "codex", "droid", "grok", "agy", "endpoint:local"],
        "canonical CLI order followed by configured Chat Completions endpoints"
    );
    assert_eq!(rows[0]["display_name"], "Claude Code");
    assert_eq!(rows[0]["installed"], false);
    assert_eq!(rows[0]["available"], false);
    assert_eq!(rows[0]["path"], serde_json::Value::Null);
    assert_eq!(rows[1]["display_name"], "Codex");
    assert_eq!(rows[1]["available"], true);
    assert_eq!(rows[3]["available"], false);
    assert_eq!(
        rows[5],
        json!({
            "name": "endpoint:local",
            "available": false,
            "path": null,
            "startup_error": null,
            "display_name": "Local: OpenAI Compatible",
            "installed": true,
            "deprecated": false,
            "deprecation_message": null,
            "supports_web_chat": false,
            "supports_agent_spawn": false,
            "unavailable_reason": "Generic OpenAI-compatible endpoints are unavailable for web chat"
        })
    );
}
