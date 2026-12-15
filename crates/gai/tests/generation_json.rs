use std::future::pending;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::generation::{JsonGenerationOutcome, JsonReplyKind};
use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

struct JsonHost {
    contents: Vec<Option<&'static str>>,
    requests: Mutex<Vec<HostRequest>>,
}

impl AiHost for JsonHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let content = {
            let mut requests = self.requests.lock().expect("requests");
            let content = self.contents[requests.len()];
            requests.push(request);
            content
        };
        Box::pin(async move {
            let Some(content) = content else {
                return pending().await;
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": content}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the fixture must never run a subprocess")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the keyless fixture has no sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn fixture(content: Option<&'static str>) -> (TextGenerationService, Arc<JsonHost>) {
    fixture_with_replies(vec![content])
}

fn fixture_with_replies(
    contents: Vec<Option<&'static str>>,
) -> (TextGenerationService, Arc<JsonHost>) {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.generation.endpoints.synthetic-json.api_base": "http://127.0.0.1:9000/v1",
            "ai.generation.endpoints.synthetic-json.model": "synthetic-json-model",
            "ai.generation.endpoints.synthetic-json.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-fallback.api_base": "http://127.0.0.1:9001/v1",
            "ai.generation.endpoints.synthetic-fallback.model": "synthetic-fallback-model",
            "ai.generation.endpoints.synthetic-fallback.protocol": "openai-compatible",
        },
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("active state document");
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "structured-generation-fixture",
    )
    .expect("keyless endpoint configuration");
    let (_, config) = watch::channel(Some(Arc::new(config)));
    let host = Arc::new(JsonHost {
        contents,
        requests: Mutex::new(Vec::new()),
    });
    let state = AiState::new(config, Arc::new(NoSecrets), host.clone());
    (TextGenerationService::new(state), host)
}

fn request() -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: "Return the synthetic record.".into(),
        provider: Some("endpoint:synthetic-json".into()),
        model: Some("synthetic-json-model".into()),
        max_tokens: Some(80),
        total_timeout_seconds: Some(1.0),
        ..TextGenerationRequest::default()
    }
}

fn fallback_request() -> TextGenerationRequest {
    TextGenerationRequest {
        provider: None,
        model: None,
        candidates: vec![
            json!("endpoint:synthetic-json/synthetic-json-model"),
            json!("endpoint:synthetic-fallback/synthetic-fallback-model"),
        ],
        ..request()
    }
}

#[tokio::test]
async fn json_outcome_returns_the_first_valid_non_object_kind_without_fallback() {
    for (reply, kind) in [
        (r#"["synthetic item"]"#, JsonReplyKind::Array),
        (r#""synthetic string""#, JsonReplyKind::String),
        ("false", JsonReplyKind::Boolean),
        ("18446744073709551616", JsonReplyKind::Integer),
        ("1e2", JsonReplyKind::Float),
        ("null", JsonReplyKind::Null),
    ] {
        let (service, host) = fixture_with_replies(vec![Some(reply), Some(r#"{"fallback":true}"#)]);
        let result = service
            .generate_json_outcome(fallback_request())
            .await
            .expect("valid JSON outcome");
        assert_eq!(result, JsonGenerationOutcome::NonObject(kind));
        let requests = host.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "http://127.0.0.1:9000/v1/chat/completions");
    }
}

#[tokio::test]
async fn json_outcome_falls_back_after_malformed_json() {
    let (service, host) =
        fixture_with_replies(vec![Some("{invalid"), Some(r#"{"fallback":true}"#)]);
    let result = service
        .generate_json_outcome(fallback_request())
        .await
        .expect("valid fallback object");
    assert_eq!(
        result,
        JsonGenerationOutcome::Object(Map::from_iter([("fallback".into(), json!(true))]))
    );
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].url, "http://127.0.0.1:9001/v1/chat/completions");
}

#[tokio::test]
async fn json_outcome_malformed_reply_keeps_the_structured_parse_error() {
    let (service, _) = fixture(Some("{invalid"));
    let result = service.generate_json_outcome(request()).await;
    assert_eq!(
        result,
        Err(GenerationError::Failed(
            "structured generation returned an invalid JSON object".into()
        ))
    );
}

#[tokio::test]
async fn configured_json_generation_still_falls_back_after_a_non_object() {
    let (service, host) = fixture_with_replies(vec![Some("[]"), Some(r#"{"fallback":true}"#)]);
    let result = service
        .generate_json(fallback_request())
        .await
        .expect("object fallback still succeeds");
    assert_eq!(result["fallback"], true);
    assert_eq!(host.requests.lock().expect("requests").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_returns_typed_object() {
    let (service, host) = fixture(Some(r#"{"ready":true,"count":2}"#));
    let result = service.generate_json(request()).await.expect("JSON object");
    assert_eq!(Value::Object(result), json!({"ready": true, "count": 2}));
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(requests[0].url, "http://127.0.0.1:9000/v1/chat/completions");
    let payload: Map<String, Value> =
        serde_json::from_slice(&requests[0].body).expect("JSON request");
    assert_eq!(payload["model"], "synthetic-json-model");
    assert_eq!(payload["response_format"], json!({"type": "json_object"}));
    assert_eq!(payload["max_tokens"], 80);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_rejects_non_object() {
    let (service, host) = fixture(Some("[true, 2]"));
    let result = service.generate_json(request()).await;
    assert!(
        matches!(result, Err(GenerationError::Failed(_))),
        "{result:?}"
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_obeys_total_deadline() {
    let (service, host) = fixture(None);
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(2), service.generate_json(request()))
        .await
        .expect("total deadline must beat the outer test watchdog");
    assert!(
        matches!(&result, Err(GenerationError::Failed(reason)) if reason.contains("exceeded total timeout")),
        "{result:?}"
    );
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}
