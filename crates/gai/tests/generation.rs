use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::handlers::handlers;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, HostTimeouts, TransportError,
};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tower_service::Service;

const PROMPT: &str = "Describe the synthetic fixture.";
const ANSWER: &str = "The synthetic fixture is ready.";
const ENDPOINT_KEY: &str = "synthetic-generation-key-sentinel";
const ENDPOINTS: [(&str, &str); 12] = [
    ("synthetic-answer", "openai-compatible"),
    ("synthetic-bad", "openai-compatible"),
    ("synthetic-blank", "openai-compatible"),
    ("synthetic-echo", "openai-compatible"),
    ("synthetic-held", "openai-compatible"),
    ("synthetic-keyless", "openai-compatible"),
    ("synthetic-wait", "openai-compatible"),
    ("synthetic-wait-two", "openai-compatible"),
    ("synthetic-rate", "openai-compatible"),
    ("synthetic-vllm", "vllm"),
    ("synthetic-lmstudio", "lmstudio"),
    ("synthetic-ollama", "ollama"),
];

#[derive(Default)]
struct RecordingHost {
    requests: Mutex<Vec<HostRequest>>,
}

impl RecordingHost {
    fn take_requests(&self) -> Vec<HostRequest> {
        std::mem::take(&mut *self.requests.lock().expect("request recording lock"))
    }
}

impl AiHost for RecordingHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        assert_generation_path(&request);
        assert_endpoint_key(&request);
        let held = request.method == Method::POST
            && matches!(
                endpoint_name(&request),
                "synthetic-wait" | "synthetic-wait-two"
            );
        let response = provider_reply(&request);
        self.requests
            .lock()
            .expect("request recording lock")
            .push(request);
        Box::pin(async move {
            if held {
                tokio::time::sleep(Duration::from_secs(60)).await;
                return Err(TransportError::Timeout);
            }
            response
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { Err(CommandError::NotFound) })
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
        unreachable!("fixture uses a synthetic plaintext endpoint key")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn endpoint_origin(name: &str) -> String {
    let index = ENDPOINTS
        .iter()
        .position(|(endpoint, _)| *endpoint == name)
        .expect("fixture endpoint");
    format!("http://127.0.0.1:{}", 18080 + index)
}

fn endpoint_name(request: &HostRequest) -> &str {
    request
        .url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|url| url.split_once('/'))
        .and_then(|(port, _)| port.parse::<usize>().ok())
        .and_then(|port| port.checked_sub(18080))
        .and_then(|index| ENDPOINTS.get(index))
        .map_or("", |(name, _)| *name)
}

fn is_generation_request(endpoint: &str, method: &str, path: &str) -> bool {
    match (method, path) {
        ("GET", "/v1/models") => endpoint == "synthetic-vllm",
        ("POST", "/api/v1/chat") => endpoint == "synthetic-lmstudio",
        ("POST", "/api/chat") => endpoint == "synthetic-ollama",
        ("POST", "/v1/chat/completions") => {
            !matches!(endpoint, "synthetic-lmstudio" | "synthetic-ollama")
        }
        _ => false,
    }
}

fn assert_generation_path(request: &HostRequest) {
    let endpoint = endpoint_name(request);
    let origin = endpoint_origin(endpoint);
    let path = request
        .url
        .strip_prefix(&origin)
        .expect("fixture URL origin");
    assert!(
        is_generation_request(endpoint, request.method.as_str(), path),
        "{endpoint}: unexpected non-generation request"
    );
}

fn assert_endpoint_key(request: &HostRequest) {
    let endpoint = endpoint_name(request);
    // Python local_provider_adapters.py:169-173, :218-219, :348-351;
    // local_provider_models.py:657-660 and agents/local_model.py:76-80 all
    // send Bearer for keyed requests, absent for keyless. Ollama chat at
    // local_provider_adapters.py:482-493 alone sends no configured key.
    let actual = request.headers.get(header::AUTHORIZATION);
    let ollama_chat = endpoint == "synthetic-ollama"
        && request.method == Method::POST
        && request.url.ends_with("/api/chat");
    if endpoint == "synthetic-keyless" || ollama_chat {
        assert!(
            actual.is_none(),
            "{endpoint}: unexpected authorization header"
        );
    } else {
        let expected = format!("Bearer {ENDPOINT_KEY}");
        assert!(
            actual.is_some_and(|value| value.as_bytes() == expected.as_bytes()),
            "{endpoint}: missing or incorrect authorization header"
        );
    }
}

fn provider_reply(request: &HostRequest) -> Result<HostResponse, TransportError> {
    let name = endpoint_name(request);
    let model = format!("{name}-model");
    let mut status = StatusCode::OK;
    let mut headers = HeaderMap::new();
    let body = if request.method == Method::GET {
        json!({"object": "list", "data": [{"id": "served-model"}]})
    } else {
        let payload: Value = serde_json::from_slice(&request.body).expect("provider JSON request");
        match name {
            "synthetic-held" => return Err(TransportError::Timeout),
            "synthetic-bad" => {
                status = StatusCode::INTERNAL_SERVER_ERROR;
                json!({"error": {"message": format!("provider rejected {ENDPOINT_KEY}")}})
            }
            "synthetic-rate" if payload["model"] == model => {
                status = StatusCode::TOO_MANY_REQUESTS;
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
                json!({"error": {"message": "synthetic rate limit"}})
            }
            "synthetic-lmstudio" => json!({
                "output": [{"type": "message", "content": ANSWER}],
                "stats": {"input_tokens": 7, "total_output_tokens": 6}
            }),
            "synthetic-ollama" => json!({
                "message": {"content": ANSWER},
                "prompt_eval_count": 7,
                "eval_count": 6
            }),
            _ => {
                let text = match name {
                    "synthetic-echo" => PROMPT,
                    "synthetic-blank" => "",
                    _ => ANSWER,
                };
                json!({
                    "choices": [{"message": {"content": text}}],
                    "usage": {"completion_tokens": 6, "prompt_tokens": 7, "total_tokens": 13},
                })
            }
        }
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(HostResponse {
        status,
        headers,
        body: Bytes::from(serde_json::to_vec(&body).expect("synthetic provider response JSON")),
    })
}

fn generation_values(profile: &[&str]) -> Value {
    let mut values = Map::new();
    for (name, protocol) in ENDPOINTS {
        let prefix = format!("ai.generation.endpoints.{name}");
        let openai = matches!(protocol, "openai-compatible" | "vllm");
        let origin = endpoint_origin(name);
        let base = if openai {
            format!("{origin}/v1")
        } else {
            origin
        };
        let model = if protocol == "vllm" {
            "auto".into()
        } else {
            format!("{name}-model")
        };
        values.insert(format!("{prefix}.api_base"), json!(base));
        values.insert(format!("{prefix}.model"), json!(model));
        values.insert(format!("{prefix}.protocol"), json!(protocol));
        if name != "synthetic-keyless" {
            values.insert(format!("{prefix}.api_key"), json!(ENDPOINT_KEY));
        }
    }
    values.insert(
        "ai.generation.profile_defaults.feature_low".into(),
        json!(profile),
    );
    Value::Object(values)
}

fn router(state: Arc<AiState>) -> Router {
    handlers(state.clone()).merge(gobby_ai::llm::generation_router(state))
}

fn harness(values: Option<Value>) -> (Router, Arc<RecordingHost>) {
    let snapshot = values.map(|active_values| {
        let document = serde_json::from_value(json!({
            "desired_values": {},
            "active_values": active_values,
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))
        .expect("active state document");
        Arc::new(
            AiConfigSnapshot::from_active(
                ActiveState {
                    revision: 41,
                    document,
                },
                "generation-fixture",
            )
            .expect("generation config snapshot"),
        )
    });
    let (_, config) = watch::channel(snapshot);
    let host = Arc::new(RecordingHost::default());
    (
        router(AiState::new(config, Arc::new(NoSecrets), host.clone())),
        host,
    )
}

async fn generate(
    router: &mut Router,
    label: &str,
    payload: &Value,
    expected: StatusCode,
) -> Value {
    let request = Request::post("/api/llm/generate")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(payload).expect("generation request JSON"),
        ))
        .expect("generation request");
    let response = router
        .call(request)
        .await
        .expect("generation router response");
    assert_eq!(
        response.status(),
        expected,
        "{label}: generation HTTP status"
    );
    let body = response
        .into_body()
        .collect()
        .await
        .expect("generation response body")
        .to_bytes();
    assert!(
        !String::from_utf8_lossy(&body).contains(ENDPOINT_KEY),
        "{label}: leaked synthetic endpoint key in response"
    );
    serde_json::from_slice(&body).expect("generation response JSON")
}

macro_rules! catalog {
    ($case:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/catalog_ai_generate_",
            $case,
            ".json"
        ))
    };
}

fn assert_transcript(requests: &[HostRequest], expected: &Value) {
    let actual: Vec<_> = requests
        .iter()
        .map(|request| {
            let origin = endpoint_origin(endpoint_name(request));
            let path = request
                .url
                .strip_prefix(&origin)
                .expect("fixture URL origin");
            let body = String::from_utf8_lossy(&request.body);
            assert!(
                !body.contains(ENDPOINT_KEY),
                "endpoint key in provider payload"
            );
            json!({
                "fake": endpoint_name(request).trim_start_matches("synthetic-"),
                "method": request.method.as_str(),
                "path": path,
                "query": {},
                "content_type": request.headers.get(header::CONTENT_TYPE)
                    .map(|value| value.to_str().expect("content type")),
                "body": if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str::<Value>(&body).expect("provider request body")
                },
            })
        })
        .collect();
    // Python llm/local.py:102-134 refreshes local context only when its service
    // exists. The generation path owns adapter requests and vLLM model resolution
    // (local.py:159-168, agents/local_model.py:436-482).
    // Red 5 restores the full recording for the green 6 collectors.
    let projected: Vec<_> = expected
        .as_array()
        .expect("recorded provider requests")
        .iter()
        .filter(|request| {
            let endpoint = format!(
                "synthetic-{}",
                request["fake"].as_str().expect("recorded fake")
            );
            let method = request["method"].as_str().expect("recorded method");
            let path = request["path"].as_str().expect("recorded path");
            is_generation_request(&endpoint, method, path)
        })
        .collect();
    assert_eq!(
        json!(actual),
        json!(projected),
        "generation-path transcript"
    );
}

async fn replay(recording: &str, config: &Value, overrides: Value) -> Vec<HostRequest> {
    let fixture: Value = serde_json::from_str(recording).expect("Python generation recording");
    let label = fixture["name"].as_str().expect("recorded case name");
    let mut payload = fixture["request"]["body"].clone();
    payload
        .as_object_mut()
        .expect("recorded request object")
        .extend(
            overrides
                .as_object()
                .expect("request overrides object")
                .clone(),
        );
    let expected = fixture["response"]["status"]
        .as_u64()
        .expect("recorded HTTP status");
    let expected = StatusCode::from_u16(u16::try_from(expected).expect("HTTP status width"))
        .expect("valid recorded HTTP status");
    let (mut router, host) = harness(Some(config.clone()));
    let actual = generate(&mut router, label, &payload, expected).await;
    assert_eq!(
        actual, fixture["response"]["body"],
        "{label}: response body"
    );
    let requests = host.take_requests();
    if let Some(effects) = fixture["side_effects"].as_array() {
        assert_transcript(&requests, &effects[0]["recorded"]);
    } else {
        assert!(requests.is_empty(), "{label}: unexpected provider traffic");
    }
    requests
}

fn post_models(requests: &[HostRequest]) -> Vec<String> {
    requests
        .iter()
        .filter(|request| request.method == Method::POST)
        .map(|request| {
            let payload: Value = serde_json::from_slice(&request.body).expect("provider payload");
            payload["model"]
                .as_str()
                .expect("provider model")
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn candidate_order_and_failure_gate_match_python() {
    let config = generation_values(&["endpoint:synthetic-answer/synthetic-answer-model"]);
    // _text_generation_service.py:746-753 selects candidates before provider/model.
    replay(
        catalog!("profile_candidate_combinations"),
        &config,
        json!({"provider": "endpoint:synthetic-absent", "model": "masked-by-candidates"}),
    )
    .await;
    replay(catalog!("candidate_fallback"), &config, json!({})).await;
    // _text_generation_service.py:762-764 selects an explicit pair before profile.
    replay(
        catalog!("explicit_binding"),
        &config,
        json!({"profile": "feature_high"}),
    )
    .await;
    replay(catalog!("system_alias_default_profile"), &config, json!({})).await;
    replay(catalog!("partial_routing"), &config, json!({})).await;
    replay(catalog!("prompt_echo_fallback"), &config, json!({})).await;
    replay(catalog!("all_unavailable"), &config, json!({})).await;

    let mut config = config;
    config["ai.generation.profile_defaults.feature_high"] =
        json!(["endpoint:synthetic-rate/healthy-model"]);
    let (mut router, host) = harness(Some(config));
    let payload = json!({
        "prompt": PROMPT,
        "candidates": [
            "endpoint:synthetic-rate/synthetic-rate-model",
            "endpoint:synthetic-rate/healthy-model"
        ],
    });
    // _text_generation_service.py:249-283 opens the per-model breaker after eight failures.
    for _ in 0..8 {
        let response = generate(&mut router, "rate limit", &payload, StatusCode::OK).await;
        assert_eq!(response["provider"], "endpoint:synthetic-rate");
        assert_eq!(response["model"], "healthy-model");
        assert_eq!(
            post_models(&host.take_requests()),
            ["synthetic-rate-model", "healthy-model"]
        );
    }

    let response = generate(&mut router, "open model breaker", &payload, StatusCode::OK).await;
    assert_eq!(response["model"], "healthy-model");
    assert_eq!(post_models(&host.take_requests()), ["healthy-model"]);
}

fn assert_transport_timeouts(requests: &[HostRequest], connect: u64, read: u64) {
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.method == Method::POST)
        .map(|request| request.timeouts)
        .collect();
    assert_eq!(
        posts,
        [HostTimeouts {
            connect: Duration::from_secs(connect),
            read: Duration::from_secs(read),
        }],
        "endpoint transport timeouts",
    );
}

async fn assert_generation_budgets(config: &Value) {
    let mut config = config.clone();
    config["ai.generation.timeout_seconds"] = json!(10);
    config["ai.generation.candidate_timeout_seconds"] = json!(4);
    config["ai.generation.cli_candidate_timeout_seconds"] = json!(9);

    let (mut router, host) = harness(Some(config.clone()));
    let started = tokio::time::Instant::now();
    let response = generate(
        &mut router,
        "fast candidate override before fallback",
        &json!({
            "prompt": PROMPT,
            "candidates": [
                "endpoint:synthetic-wait/synthetic-wait-model",
                "endpoint:synthetic-answer/synthetic-answer-model",
            ],
            "candidate_timeout_seconds": 6,
            "cli_candidate_timeout_seconds": 2,
            "total_timeout_seconds": 10,
        }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(response["provider"], "endpoint:synthetic-answer");
    assert_eq!(
        started.elapsed().as_secs(),
        6,
        "fast override under the paused clock"
    );
    assert_eq!(
        post_models(&host.take_requests()),
        ["synthetic-wait-model", "synthetic-answer-model"],
        "one fast timeout precedes fallback"
    );

    let (mut router, host) = harness(Some(config));
    let started = tokio::time::Instant::now();
    let response = generate(
        &mut router,
        "configured total cap covers all attempts",
        &json!({
            "prompt": PROMPT,
            "candidates": [
                "endpoint:synthetic-wait/synthetic-wait-model",
                "endpoint:synthetic-wait-two/synthetic-wait-two-model",
                "endpoint:synthetic-answer/synthetic-answer-model",
            ],
            "candidate_timeout_seconds": 6,
            "cli_candidate_timeout_seconds": 20,
            "total_timeout_seconds": 30,
        }),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(response, json!({"detail": "Text generation failed"}));
    assert_eq!(
        started.elapsed().as_secs(),
        10,
        "total override clamps to config"
    );
    assert_eq!(
        post_models(&host.take_requests()),
        ["synthetic-wait-model", "synthetic-wait-two-model"],
        "aggregate deadline cancels the second attempt before fallback"
    );
}

#[tokio::test(start_paused = true)]
async fn endpoint_payloads_and_generation_errors_match_python() {
    let config = generation_values(&["endpoint:synthetic-answer/synthetic-answer-model"]);
    let requests = replay(catalog!("candidate_list"), &config, json!({})).await;
    assert_transport_timeouts(&requests, 5, 120);
    replay(catalog!("local_success"), &config, json!({})).await;
    replay(catalog!("blank_output"), &config, json!({})).await;
    replay(catalog!("usage"), &config, json!({})).await;
    replay(catalog!("structured_reasoning"), &config, json!({})).await;
    replay(catalog!("cwd_validation"), &config, json!({})).await;
    replay(catalog!("unknown_binding"), &config, json!({})).await;
    let requests = replay(catalog!("provider_failure"), &config, json!({})).await;
    for request in requests {
        assert!(
            !format!("{request:?}").contains(ENDPOINT_KEY),
            "endpoint key in request diagnostics"
        );
    }
    replay(catalog!("timeout_caps"), &config, json!({})).await;
    // servers/routes/llm.py:100-116 applies overrides without changing wire fields.
    replay(
        catalog!("timeout_caps"),
        &config,
        json!({"total_timeout_seconds": 25, "candidate_timeout_seconds": 15, "cli_candidate_timeout_seconds": 30}),
    )
    .await;
    assert_generation_budgets(&config).await;
    // ai/endpoints.py:58-69 normalizes a codex endpoint selector to its binding.
    replay(
        catalog!("usage"),
        &config,
        json!({"provider": "codex", "model": "endpoint:synthetic-answer/synthetic-answer-model"}),
    )
    .await;

    let (mut keyless_router, keyless_host) = harness(Some(config.clone()));
    let keyless = generate(
        &mut keyless_router,
        "keyless OpenAI endpoint",
        &json!({
            "prompt": PROMPT,
            "provider": "endpoint:synthetic-keyless",
            "model": "synthetic-keyless-model",
        }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(keyless["text"], ANSWER);
    assert_eq!(keyless["provider"], "endpoint:synthetic-keyless");
    assert_eq!(
        post_models(&keyless_host.take_requests()),
        ["synthetic-keyless-model"]
    );

    for (name, model, path, expected) in [
        // llm/local.py:159-168 resolves vLLM served model; local_provider_adapters.py:248-295
        // sends the OpenAI-compatible chat payload.
        (
            "synthetic-vllm",
            "auto",
            "/v1/chat/completions",
            json!({
                "model": "served-model",
                "messages": [
                    {"role": "system", "content": "Use the fixture."},
                    {"role": "user", "content": PROMPT},
                ],
                "max_tokens": 17,
            }),
        ),
        // local_provider_adapters.py:377-385 constructs LM Studio's native chat payload.
        (
            "synthetic-lmstudio",
            "synthetic-lmstudio-model",
            "/api/v1/chat",
            json!({
                "model": "synthetic-lmstudio-model",
                "input": PROMPT,
                "system_prompt": "Use the fixture.",
                "stream": false,
                "store": false,
                "max_output_tokens": 17,
            }),
        ),
        // local_provider_adapters.py:435-458, :513-539 construct the Ollama payload.
        (
            "synthetic-ollama",
            "synthetic-ollama-model",
            "/api/chat",
            json!({
                "model": "synthetic-ollama-model",
                "messages": [
                    {"role": "system", "content": "Use the fixture."},
                    {"role": "user", "content": PROMPT},
                ],
                "stream": false,
                "keep_alive": -1,
                "options": {"num_predict": 17},
            }),
        ),
    ] {
        let (mut router, host) = harness(Some(config.clone()));
        let payload = json!({
            "prompt": PROMPT,
            "provider": format!("endpoint:{name}"),
            "model": model,
            "system_prompt": "Use the fixture.",
            "max_tokens": 17,
        });
        let response = generate(&mut router, name, &payload, StatusCode::OK).await;
        assert_eq!(response["text"], ANSWER, "{name}: generated text");
        assert_eq!(
            response["usage"],
            json!({"prompt_tokens": 7, "completion_tokens": 6, "total_tokens": 13})
        );
        let requests = host.take_requests();
        let posts: Vec<_> = requests
            .iter()
            .filter(|request| request.method == Method::POST)
            .collect();
        assert_eq!(posts.len(), 1, "{name}: provider POST count");
        assert_eq!(posts[0].url, format!("{}{path}", endpoint_origin(name)));
        let actual: Value = serde_json::from_slice(&posts[0].body).expect("endpoint payload");
        assert_eq!(actual, expected, "{name}: endpoint payload");
        if name == "synthetic-vllm" {
            assert_eq!(requests.len(), 2, "vLLM resolves once before generation");
            assert!(
                requests
                    .iter()
                    .take_while(|request| request.method != Method::POST)
                    .any(|request| request.method == Method::GET
                        && request.url == format!("{}{}/models", endpoint_origin(name), "/v1")),
                "vLLM auto uses a model-list result before POST",
            );
            assert_transport_timeouts(&requests, 5, 120);
        } else {
            assert_transport_timeouts(&requests, 300, 300);
        }
    }

    let (mut router, host) = harness(None);
    let actual = generate(
        &mut router,
        "missing configuration",
        &json!({"prompt": PROMPT}),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(actual, json!({"detail": "Daemon config not found"}));
    assert!(
        host.take_requests().is_empty(),
        "missing config: provider I/O"
    );
}

fn image_data_url(bytes: usize) -> String {
    let mut data_url = "data:image/png;base64,".to_owned();
    data_url.push_str(&"AAAA".repeat(bytes / 3));
    data_url.push_str(match bytes % 3 {
        0 => "",
        1 => "AA==",
        _ => "AAA=",
    });
    data_url
}

#[tokio::test]
async fn generation_image_bounds_precede_provider_io() {
    const MIB: usize = 1024 * 1024;
    let (mut router, host) = harness(Some(generation_values(&[])));
    let cases = [
        (
            "malformed",
            vec!["data:image/png;base64,%%%".into()],
            "Invalid image base64:",
        ),
        (
            "excess padding after full quantum (two)",
            vec!["data:image/png;base64,AAAA==".into()],
            "Invalid image base64:",
        ),
        (
            "excess padding after partial quantum",
            vec!["data:image/png;base64,AAA==".into()],
            "Invalid image base64:",
        ),
        (
            "excess padding after full quantum (one)",
            vec!["data:image/png;base64,AAAA=".into()],
            "Invalid image base64:",
        ),
        (
            "count",
            vec![image_data_url(1); 9],
            "Too many images (max 8):",
        ),
        (
            "single byte limit",
            vec![image_data_url(5 * MIB + 1)],
            "Image exceeds 5242880 byte limit:",
        ),
        (
            "aggregate byte limit",
            vec![image_data_url(5 * MIB); 5],
            "Images exceed 25165824 byte aggregate limit:",
        ),
    ];
    for (label, images, detail) in cases {
        let response = generate(
            &mut router,
            label,
            &json!({
                "prompt": PROMPT,
                "images": images,
                "provider": "endpoint:synthetic-answer",
                "model": "synthetic-answer-model",
            }),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(
            response["detail"]
                .as_str()
                .is_some_and(|actual| actual.starts_with(detail)),
            "{label}: Python image error detail",
        );
        assert!(
            host.take_requests().is_empty(),
            "{label}: provider I/O before validation"
        );
    }

    // Python accepts non-canonical trailing bits just like canonical padding.
    // Select an absent binding to observe acceptance without contacting a provider.
    for encoded in ["QQ==", "QR=="] {
        let response = generate(
            &mut router,
            encoded,
            &json!({
                "prompt": PROMPT,
                "images": [format!("data:image/png;base64,{encoded}")],
                "provider": "endpoint:synthetic-absent",
                "model": "synthetic-absent-model",
            }),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(response["code"], "capability_unavailable", "{encoded}");
        assert!(host.take_requests().is_empty(), "{encoded}: provider I/O");
    }

    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let checkout = checkout.ancestors().nth(2).expect("repository root");
    assert!(
        !checkout.join("absent.png").exists(),
        "recorded absent image fixture"
    );
    let recording = catalog!("invalid_images").replace(
        "@checkout@",
        checkout.to_str().expect("fixture checkout path"),
    );
    replay(&recording, &generation_values(&[]), json!({})).await;
}

/// Holds every sealed-key open far past the test's total budget: a synthetic stand-in for a
/// slow adapter initialization, with no credential behind it.
struct HeldSecrets;

impl SecretSource for HeldSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Err(SecretError::InvalidToken)
        })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn total_timeout_bounds_adapter_initialization() {
    const ENDPOINT: &str = "synthetic-held-init";
    const MODEL: &str = "synthetic-held-init-model";
    const REFERENCE: &str = "$secret:synthetic-held-init";
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let key = format!("{prefix}.api_key");
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {
            (format!("{prefix}.api_base")): "https://synthetic-held-init.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): MODEL,
            (key.clone()): REFERENCE,
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {
            (key): {"reference": REFERENCE, "fingerprint": "fp-held", "sealed": "seal-held"},
        },
    }))
    .expect("active state document");
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 41,
            document,
        },
        "generation-fixture",
    )
    .expect("held endpoint config snapshot");
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    let state = AiState::new(
        config,
        Arc::new(HeldSecrets),
        Arc::new(RecordingHost::default()),
    );
    let service = gobby_ai::llm::TextGenerationService::new(state);
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        service.generate_result(gobby_ai::llm::TextGenerationRequest {
            provider: Some(format!("endpoint:{ENDPOINT}")),
            model: Some(MODEL.into()),
            prompt: PROMPT.into(),
            total_timeout_seconds: Some(1.0),
            ..Default::default()
        }),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(
            &result,
            Ok(Err(gobby_ai::llm::GenerationError::Failed(message)))
                if message == "Text generation exceeded total timeout (1s)"
        ),
        "a held adapter initialization ends at the total timeout: {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the total timeout bounds adapter initialization: {elapsed:?}"
    );
}
