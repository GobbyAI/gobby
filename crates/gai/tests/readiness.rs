//! Ordinary local-provider readiness and recovery through an in-process host.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, EmbeddingBinding, SecretSource};
use gobby_ai::handlers::handlers;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::readiness::ensure_ready;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_service::Service;

const LMS: &str = "http://127.0.0.1:1234/v1";
const OLLAMA: &str = "http://127.0.0.1:11434/v1";
const MODEL: &str = "synthetic-embed";
const LMS_MODEL: &str = "qwen/qwen3-embedding-0.6b@q8_0";

struct NoSecrets;
impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("ordinary readiness fixtures have no sealed values")
    }
    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("ordinary readiness fixtures have no secrets")
    }
}

enum Action {
    Http(Method, &'static str, Result<HostResponse, TransportError>),
    Command(Vec<&'static str>, CommandOutput),
}

struct LocalFixture {
    script: Mutex<VecDeque<Action>>,
    http: Mutex<Vec<Value>>,
    commands: Mutex<Vec<Value>>,
    tool: Option<&'static str>,
}

impl LocalFixture {
    fn new(tool: Option<&'static str>, script: impl IntoIterator<Item = Action>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            http: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            tool,
        }
    }
    fn consume(&self) -> Action {
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected synthetic host action")
    }
    fn done(&self) {
        assert!(
            self.script.lock().unwrap().is_empty(),
            "unconsumed scripted host actions"
        );
    }
    fn clear_recordings(&self) {
        self.http.lock().unwrap().clear();
        self.commands.lock().unwrap().clear();
    }
    fn recorded_http(&self, fake: &str) -> Vec<Value> {
        self.http
            .lock()
            .unwrap()
            .iter()
            .filter(|call| !call["body"].is_null())
            .map(|call| {
                let mut call = call.clone();
                call["fake"] = json!(fake);
                call
            })
            .collect()
    }
}

impl AiHost for LocalFixture {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let Action::Http(method, suffix, result) = self.consume() else {
                panic!("expected local HTTP call")
            };
            assert_eq!(request.method, method);
            assert!(request.url.ends_with(suffix), "expected {suffix}");
            if result.is_ok() {
                let body = if request.body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&request.body).expect("synthetic HTTP body")
                };
                self.http.lock().unwrap().push(json!({
                    "method": method.as_str(), "path": suffix, "query": {},
                    "content_type": request.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()), "body": body,
                }));
            }
            result
        })
    }
    fn run(&self, argv: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        let Action::Command(expected, output) = self.consume() else {
            panic!("expected synthetic CLI call")
        };
        assert_eq!(argv, expected);
        self.commands
            .lock()
            .unwrap()
            .push(json!({"name":argv[0],"argv":&argv[1..]}));
        Box::pin(async move { Ok(output) })
    }
    fn which(&self, program: &str) -> Option<PathBuf> {
        self.tool.filter(|tool| *tool == program).map(PathBuf::from)
    }
    fn jitter(&self, low: f64, high: f64) -> f64 {
        (low + high) / 2.0
    }
}

fn state(base: &str, model: &str, host: Arc<LocalFixture>) -> Arc<AiState> {
    let snapshot = AiConfigSnapshot::from_active(ActiveState {
        revision: 1,
        document: serde_json::from_value(json!({
            "desired_values": {},
            "active_values": {"ai.embeddings.api_base": base, "ai.embeddings.model": model, "ai.embeddings.dim": 2},
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
            "desired_bindings": {}, "active_bindings": {},
        })).unwrap(),
    }, "local-readiness-fixture").expect("valid local configuration");
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    AiState::new(config, Arc::new(NoSecrets), host)
}

fn binding(base: &str, model: &str) -> EmbeddingBinding {
    EmbeddingBinding {
        model: model.into(),
        api_base: Some(base.into()),
        api_key: None,
        dim: 2,
        query_prefix: None,
    }
}

fn http(method: Method, path: &'static str, status: StatusCode, body: Value) -> Action {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    Action::Http(
        method,
        path,
        Ok(HostResponse {
            status,
            headers,
            body: Bytes::from(body.to_string()),
        }),
    )
}
fn post(status: StatusCode, body: Value) -> Action {
    http(Method::POST, "/v1/embeddings", status, body)
}
fn vector() -> Action {
    post(
        StatusCode::OK,
        json!({"data":[{"index":0,"embedding":[0.25,0.5]}]}),
    )
}
fn connection() -> Action {
    Action::Http(
        Method::POST,
        "/v1/embeddings",
        Err(TransportError::Connect(
            "synthetic connection failed".into(),
        )),
    )
}
fn command(argv: &[&'static str], stdout: &str) -> Action {
    Action::Command(
        argv.to_vec(),
        CommandOutput {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        },
    )
}
fn recovery() -> [Action; 3] {
    [
        command(&["lms", "server", "status"], "running"),
        http(
            Method::GET,
            "/v1/models",
            StatusCode::OK,
            json!({"data":[]}),
        ),
        vector(),
    ]
}
fn no_models() -> Action {
    post(
        StatusCode::BAD_REQUEST,
        json!({"error":{"message":"No models loaded"}}),
    )
}
fn ollama_missing() -> Action {
    post(
        StatusCode::NOT_FOUND,
        json!({"error":{"message":"model synthetic-embed not found, try pulling it first"}}),
    )
}
fn bad_request() -> Action {
    post(
        StatusCode::BAD_REQUEST,
        json!({"error":{"message":"ordinary bad request"}}),
    )
}

async fn send(mut router: Router, input: &Value, expected: &Value, context: &str) {
    let request = Request::post("/api/embeddings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(input.to_string()))
        .unwrap();
    let response = Service::call(&mut router, request).await.unwrap();
    assert_eq!(
        u64::from(response.status().as_u16()),
        expected["status"].as_u64().unwrap(),
        "{context}"
    );
    assert_eq!(
        response.headers()[header::CONTENT_TYPE].to_str().unwrap(),
        "application/json",
        "{context}"
    );
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        expected["body"],
        "{context}"
    );
}
fn success(model: &str) -> Value {
    json!({"status":200,"body":{"embeddings":[[0.25,0.5]],"model":model,"dim":2}})
}
fn failure(detail: &str) -> Value {
    json!({"status":400,"body":{"detail":detail}})
}

async fn replay(router: Router, host: &LocalFixture, fixture: &str) {
    let case: Value = serde_json::from_str(fixture).expect("recorded local-provider fixture");
    host.clear_recordings();
    send(
        router,
        &case["request"]["body"],
        &case["response"],
        case["name"].as_str().unwrap(),
    )
    .await;
    let fake = case["side_effects"][0]["match"]["fakes"][0]
        .as_str()
        .unwrap();
    assert_eq!(
        host.recorded_http(fake),
        case["side_effects"][0]["recorded"]
            .as_array()
            .unwrap()
            .clone(),
        "recorded provider calls"
    );
    assert_eq!(
        *host.commands.lock().unwrap(),
        case["side_effects"][1]["recorded"]
            .as_array()
            .unwrap()
            .clone(),
        "recorded CLI calls"
    );
}

#[tokio::test(start_paused = true)]
async fn lmstudio_connection_recovery_is_cooled_down() {
    let mut script = Vec::new();
    // The first application request exhausts the SDK retries, runs one readiness
    // pass, and retries once. The subsequent recorded request is a normal hit.
    script.extend([connection(), connection(), connection()]);
    script.extend(recovery());
    script.extend([vector(), vector()]);
    // No second readiness pass inside the cooldown. The recorded seed's effect
    // is reproduced through the prior in-process request, without MCP traffic.
    script.extend([connection(), connection(), connection()]);
    // Once beyond the cooldown, another ordinary request can recover. This
    // application retry receives a fixed provider error (S4 row 3).
    script.extend([connection(), connection(), connection()]);
    script.extend(recovery());
    script.push(bad_request());
    let host = Arc::new(LocalFixture::new(Some("lms"), script));
    let app = handlers(state(LMS, MODEL, host.clone()));
    send(
        app.clone(),
        &json!({"input":"synthetic embedding readiness check"}),
        &success(MODEL),
        "seed local readiness recovery",
    )
    .await;
    assert_eq!(
        *host.commands.lock().unwrap(),
        vec![json!({"name":"lms","argv":["server","status"]})]
    );
    replay(
        app.clone(),
        &host,
        include_str!(
            "../../../tests/contracts/v3/catalog_ai_embeddings_lmstudio_down_recover_case.json"
        ),
    )
    .await;
    replay(
        app.clone(),
        &host,
        include_str!(
            "../../../tests/contracts/v3/catalog_ai_embeddings_lmstudio_down_cooldown.json"
        ),
    )
    .await;
    tokio::time::advance(Duration::from_secs(60)).await;
    send(
        app,
        &json!({"input":"synthetic embedding after cooldown"}),
        &failure("Embedding failed after LM Studio recovery: Error code: 400"),
        "eligible next recovery",
    )
    .await;
    assert_eq!(
        *host.commands.lock().unwrap(),
        vec![json!({"name":"lms","argv":["server","status"]})]
    );
    host.done();
}

#[tokio::test(start_paused = true)]
async fn lmstudio_starts_loads_and_rechecks_model() {
    let host = Arc::new(LocalFixture::new(
        Some("lms"),
        [
            command(&["lms", "server", "status"], "stopped"),
            command(&["lms", "server", "start"], "started"),
            http(
                Method::GET,
                "/v1/models",
                StatusCode::OK,
                json!({"data":[]}),
            ),
            post(StatusCode::OK, json!({"data":[]})),
            command(&["lms", "ps"], ""),
            command(&["lms", "load", LMS_MODEL, "-y"], "loaded"),
            vector(),
        ],
    ));
    let ai = state(LMS, LMS_MODEL, host.clone());
    let result = ensure_ready(&ai, &binding(LMS, LMS_MODEL)).await;
    assert!(result.healthy, "ordinary LM Studio readiness must succeed");
    assert_eq!(result.reason, None);
    assert_eq!(
        *host.commands.lock().unwrap(),
        vec![
            json!({"name":"lms","argv":["server","status"]}),
            json!({"name":"lms","argv":["server","start"]}),
            json!({"name":"lms","argv":["ps"]}),
            json!({"name":"lms","argv":["load",LMS_MODEL,"-y"]}),
        ]
    );
    host.done();
    let missing = Arc::new(LocalFixture::new(None, []));
    let ai = state(LMS, LMS_MODEL, missing.clone());
    let result = ensure_ready(&ai, &binding(LMS, LMS_MODEL)).await;
    assert!(!result.healthy);
    assert_eq!(
        result.reason.as_deref(),
        Some("LM Studio CLI not found on PATH")
    );
    assert!(missing.http.lock().unwrap().is_empty());
    assert!(missing.commands.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn ollama_reload_requires_loopback_and_matching_error() {
    // In-process twin of catalog_ai/embedding_targets.py: ollama_not_found_reload.
    let host = Arc::new(LocalFixture::new(
        Some("ollama"),
        [
            ollama_missing(),
            command(&["ollama", "pull", MODEL], ""),
            vector(),
        ],
    ));
    let app = handlers(state(OLLAMA, MODEL, host.clone()));
    send(
        app,
        &json!({"input":"synthetic missing model"}),
        &success(MODEL),
        "ordinary Ollama reload",
    )
    .await;
    assert_eq!(
        *host.commands.lock().unwrap(),
        vec![json!({"name":"ollama","argv":["pull",MODEL]})]
    );
    assert_eq!(host.recorded_http("ollama").len(), 2);
    host.done();
    let host = Arc::new(LocalFixture::new(
        Some("lms"),
        [
            no_models(),
            command(&["lms", "ps"], ""),
            command(&["lms", "load", LMS_MODEL, "-y"], "loaded"),
            vector(),
        ],
    ));
    let app = handlers(state(LMS, MODEL, host.clone()));
    replay(
        app,
        &host,
        include_str!(
            "../../../tests/contracts/v3/catalog_ai_embeddings_lmstudio_no_models_reload.json"
        ),
    )
    .await;
    host.done();
    let host = Arc::new(LocalFixture::new(
        Some("ollama"),
        [
            ollama_missing(),
            command(&["ollama", "pull", MODEL], ""),
            bad_request(),
        ],
    ));
    let app = handlers(state(OLLAMA, MODEL, host.clone()));
    send(
        app,
        &json!({"input":"synthetic model retry"}),
        &failure("Embedding failed after model reload: Error code: 400"),
        "ordinary reload retry error",
    )
    .await;
    host.done();
}
