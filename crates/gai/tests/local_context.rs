use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::generation_router;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_service::Service;

const ORIGIN: &str = "http://127.0.0.1:9123";
const MODEL: &str = "fixture-model";
const ANSWER: &str = "Synthetic local generation result.";

struct LocalHost {
    protocol: &'static str,
    requests: Mutex<Vec<HostRequest>>,
}

impl AiHost for LocalHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let path = request.url.strip_prefix(ORIGIN).expect("fixture origin");
        let body = match (self.protocol, &request.method, path) {
            ("openai-compatible", &Method::GET, "/v1/models") => json!({
                "data": [{"id": MODEL, "context_length": 32768},
                         {"model": MODEL, "context_window": 16384}]
            }),
            ("vllm", &Method::GET, "/v1/models") => {
                json!({"data": [{"id": MODEL, "max_model_len": 8192}]})
            }
            ("lmstudio", &Method::GET, "/api/v1/models") => json!({
                "models": [{"type": "llm", "key": MODEL, "max_context_length": 65536,
                    "digest": "sha256:fixture-artifact", "revision": "fixture-revision",
                    "loaded_instances": [{"id": "fixture-instance",
                        "config": {"context_length": 4096}}]}]
            }),
            ("ollama", &Method::POST, "/api/show") => {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).expect("show payload"),
                    json!({"model": MODEL})
                );
                json!({"model_info": {"general.architecture": "llama", "llama.context_length": 32768}})
            }
            ("ollama", &Method::GET, "/api/ps") => {
                json!({"models": [{"model": MODEL, "context_length": 8192}]})
            }
            ("openai-compatible" | "vllm", &Method::POST, "/v1/chat/completions") => {
                json!({"choices": [{"message": {"content": ANSWER}}]})
            }
            ("lmstudio", &Method::POST, "/api/v1/chat") => {
                json!({"output": [{"type": "message", "content": ANSWER}]})
            }
            ("ollama", &Method::POST, "/api/chat") => {
                json!({"message": {"content": ANSWER}})
            }
            _ => panic!("unexpected fixture request: {} {path}", request.method),
        };
        self.requests
            .lock()
            .expect("fixture requests")
            .push(request);
        Box::pin(async move {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(serde_json::to_vec(&body).expect("fixture response")),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        unreachable!("local context uses only synthetic HTTP")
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
        unreachable!("keyless context fixture")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn fixture(protocol: &'static str) -> (Router, Arc<LocalHost>) {
    let base = if matches!(protocol, "openai-compatible" | "vllm") {
        format!("{ORIGIN}/v1")
    } else {
        ORIGIN.to_owned()
    };
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.endpoints.fixture.api_base": base,
            "ai.generation.endpoints.fixture.model": MODEL,
            "ai.generation.endpoints.fixture.protocol": protocol,
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    }))
    .expect("fixture config document");
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 41,
            document,
        },
        "local-context-fixture",
    )
    .expect("fixture config snapshot");
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    let host = Arc::new(LocalHost {
        protocol,
        requests: Mutex::new(Vec::new()),
    });
    let state = AiState::new(config, Arc::new(NoSecrets), host.clone());
    (generation_router(state), host)
}

async fn generate(router: &mut Router) -> Value {
    let payload =
        json!({"prompt": "Describe the fixture.", "provider": "endpoint:fixture", "model": MODEL});
    let request = Request::post("/api/llm/generate")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&payload).expect("fixture request JSON"),
        ))
        .expect("fixture request");
    let response = router.call(request).await.expect("generation response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("generation response JSON")
}

#[tokio::test]
async fn endpoint_collectors_and_identity_match_python() {
    // LocalLLMProvider.generate_text_result resolves, refreshes, then generates
    // (llm/local.py:195-217). The vLLM catalog is fetched once for resolution
    // and once for observation (local_context_vllm.py:131-205).
    let cases: [(&str, &[&str]); 4] = [
        (
            "openai-compatible",
            &["GET /v1/models", "POST /v1/chat/completions"],
        ),
        (
            "vllm",
            &[
                "GET /v1/models",
                "GET /v1/models",
                "POST /v1/chat/completions",
            ],
        ),
        ("lmstudio", &["GET /api/v1/models", "POST /api/v1/chat"]),
        (
            "ollama",
            &["POST /api/show", "GET /api/ps", "POST /api/chat"],
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (protocol, transcript) in cases {
        let (mut router, host) = fixture(protocol);
        let response = generate(&mut router).await;
        assert_eq!(response["text"], ANSWER, "{protocol}");
        assert_eq!(response["provider"], "endpoint:fixture", "{protocol}");
        assert_eq!(response["model"], MODEL, "{protocol}");
        let requests = host.requests.lock().expect("fixture requests");
        actual.push((
            protocol,
            requests
                .iter()
                .map(|request| {
                    format!(
                        "{} {}",
                        request.method,
                        request.url.strip_prefix(ORIGIN).expect("fixture origin")
                    )
                })
                .collect::<Vec<_>>(),
        ));
        expected.push((
            protocol,
            transcript
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect::<Vec<_>>(),
        ));
    }
    assert_eq!(actual, expected, "local collectors precede generation");
}
