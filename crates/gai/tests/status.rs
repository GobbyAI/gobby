//! Handler-level replay of the recorded Python embedding read envelopes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::handlers::handlers;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_service::Service;

const LOCAL_ENDPOINT: &str = "http://127.0.0.1:9/v1";

struct ReadFixture;

impl SecretSource for ReadFixture {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("embedding read replay does not resolve secrets")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("embedding read replay does not resolve secrets")
    }
}

impl AiHost for ReadFixture {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("embedding metadata reads do not send provider requests")
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("embedding metadata reads do not launch a process")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn state(values: Option<Value>) -> Arc<AiState> {
    let snapshot = values.map(|values| {
        Arc::new(
            AiConfigSnapshot::from_active(
                ActiveState {
                    revision: 1,
                    document: serde_json::from_value(json!({
                        "desired_values": {},
                        "active_values": values,
                        "desired_overrides": {},
                        "pending_restart_keys": [],
                        "failed_live_keys": {},
                        "desired_bindings": {},
                        "active_bindings": {},
                    }))
                    .expect("fixture active state"),
                },
                "embedding-read-fixture",
            )
            .expect("valid synthetic embedding config"),
        )
    });
    let (_, config) = watch::channel(snapshot);
    AiState::new(config, Arc::new(ReadFixture), Arc::new(ReadFixture))
}

fn configured_values() -> Value {
    json!({
        "ai.embeddings.api_base": LOCAL_ENDPOINT,
        "ai.embeddings.model": "synthetic-embed",
        "ai.embeddings.dim": 2,
    })
}

async fn assert_response(config: Option<Value>, path: &str, expected: &Value, context: &str) {
    let mut router = handlers(state(config));
    let request = Request::builder().uri(path).body(Body::empty()).unwrap();
    let response = Service::call(&mut router, request).await.unwrap();
    assert_eq!(
        u64::from(response.status().as_u16()),
        expected["status"].as_u64().unwrap(),
        "{context}"
    );
    assert_eq!(
        response.headers()[header::CONTENT_TYPE].to_str().unwrap(),
        expected["headers"]["content-type"].as_str().unwrap(),
        "{context}"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).expect("JSON response body");
    assert_eq!(body, expected["body"], "{context}");
}

async fn replay(fixture: &str, values: Value) {
    let mut case: Value = serde_json::from_str(fixture).expect("recorded HTTP fixture");
    // The local fixture records a normalized port; use the recorded sample in the
    // synthetic config, leaving every other field of the response unchanged.
    let replacements: Vec<_> = case["normalizers"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(pointer, normalizer)| {
            (
                pointer.clone(),
                normalizer["sample"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for (pointer, sample) in replacements {
        let value = case
            .pointer_mut(&pointer)
            .expect("recorded normalizer target");
        *value = Value::String(value.as_str().unwrap().replace("@pattern@", &sample));
    }
    assert_response(
        Some(values),
        case["request"]["path"].as_str().unwrap(),
        &case["response"],
        case["name"].as_str().unwrap(),
    )
    .await;
}

#[tokio::test]
async fn embeddings_status_matches_python() {
    for (fixture, values) in [
        (
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_embeddings_status_configured.json"
            ),
            configured_values(),
        ),
        (
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_embeddings_status_cloud_default.json"
            ),
            json!({"ai.embeddings.model": "text-embedding-3-small"}),
        ),
        (
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_embeddings_status_unconfigured.json"
            ),
            json!({}),
        ),
    ] {
        replay(fixture, values).await;
    }
}

#[tokio::test]
async fn embeddings_doctor_matches_python() {
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_doctor_ok.json"),
        configured_values(),
    )
    .await;
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_doctor_no_config.json"),
        json!({}),
    )
    .await;
    assert_response(
        None,
        "/api/embeddings/doctor",
        &json!({
            "status": 503,
            "headers": {"content-type": "application/json"},
            "body": {"detail": "Daemon config not found"},
        }),
        "Python doctor with absent daemon config",
    )
    .await;
}

#[tokio::test]
async fn embeddings_status_without_snapshot_is_unavailable() {
    let reason = "No daemon embedding config supplied.";
    assert_response(None, "/api/embeddings/status", &json!({
        "status": 200,
        "headers": {"content-type": "application/json"},
        "body": {
            "embedding_enabled": false,
            "capability": "embed",
            "available": false,
            "state": "unavailable",
            "provider": "local",
            "model": null,
            "dim": null,
            "reason": reason,
            "endpoint": null,
            "api_base_configured": false,
            "api_key_configured": false,
            "metadata": {"endpoint": null, "api_base_configured": false, "api_key_configured": false},
            "bindings": [{
                "capability": "embed", "provider": "local", "adapter_style": "openai_compatible",
                "available": false, "reason": reason, "models": [], "strict_models": false,
                "metadata": {},
            }],
        },
    }), "Python status with absent daemon config").await;
}

#[tokio::test]
async fn embedding_status_does_not_publish_credentials() {
    // Config validation refuses userinfo in api_base (Python validate_endpoint_url), so
    // only the query and fragment can carry a credential this far; display_api_base's
    // unit test covers userinfo.
    const QUERY: &str = "fixture-query-sentinel";
    const FRAGMENT: &str = "fixture-fragment-sentinel";
    let api_base = format!("http://127.0.0.1:9/v1?token={QUERY}#{FRAGMENT}");
    let mut router = handlers(state(Some(json!({
        "ai.embeddings.api_base": api_base,
        "ai.embeddings.model": "synthetic-embed",
        "ai.embeddings.dim": 2,
    }))));
    let request = Request::builder()
        .uri("/api/embeddings/status")
        .body(Body::empty())
        .unwrap();
    let response = Service::call(&mut router, request).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = std::str::from_utf8(&bytes).expect("UTF-8 response body");
    for sentinel in [QUERY, FRAGMENT] {
        assert!(!text.contains(sentinel), "status published {sentinel}");
    }
    let body: Value = serde_json::from_slice(&bytes).expect("JSON response body");
    assert_eq!(body["endpoint"], "http://127.0.0.1:9/v1");
    assert_eq!(body["metadata"]["endpoint"], "http://127.0.0.1:9/v1");
    assert_eq!(body["api_base_configured"], true);
}
