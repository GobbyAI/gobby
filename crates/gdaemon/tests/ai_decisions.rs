use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::{Router, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

const TYPE_ROUTING: &str =
    include_str!("../../../tests/contracts/v3/catalog_ai_decisions_type_routing.json");
const PARTIAL_SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/catalog_ai_decisions_partial_success.json");
const MANIFEST: &str = include_str!("../../../tests/contracts/v3/manifest.json");

#[path = "ai_decisions/long_context.rs"]
mod long_context;
#[path = "ai_decisions/openrouter_bounds.rs"]
mod openrouter_bounds;
#[path = "ai_decisions/workers.rs"]
mod workers;

struct LoopbackHost {
    client: Client<HttpConnector, Full<Bytes>>,
    authorities: Vec<String>,
}

impl AiHost for LoopbackHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let uri: Uri = request.url.parse().expect("fixture request URI");
            assert!(
                uri.authority().is_some_and(|authority| self
                    .authorities
                    .iter()
                    .any(|a| a == authority.as_str())),
                "request must target a test responder: {uri}"
            );
            let mut call = Request::new(Full::new(request.body));
            *call.method_mut() = request.method;
            *call.uri_mut() = uri;
            *call.headers_mut() = request.headers;
            let reply = self
                .client
                .request(call)
                .await
                .map_err(|error| TransportError::Other(error.to_string()))?;
            let (parts, body) = reply.into_parts();
            let body = body
                .collect()
                .await
                .map_err(|error| TransportError::Other(error.to_string()))?
                .to_bytes();
            Ok(HostResponse {
                status: parts.status,
                headers: parts.headers,
                body,
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { panic!("decision routing must not start a process") })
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
        Box::pin(async { panic!("ordinary decision routing must not open a sealed value") })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

type RecordedRequest = (String, Value);

async fn fixture(recording: &Value) -> (Arc<AiState>, mpsc::UnboundedReceiver<RecordedRequest>) {
    fixture_with_settings(recording, Map::new()).await
}

async fn fixture_with_settings(
    recording: &Value,
    overrides: Map<String, Value>,
) -> (Arc<AiState>, mpsc::UnboundedReceiver<RecordedRequest>) {
    let manifest: Value = serde_json::from_str(MANIFEST).expect("v3 catalog manifest");
    let group_name = recording["group"].as_str().expect("recorded group");
    let group = &manifest["groups"]["catalog_ai"][group_name];
    let (seen, requests) = mpsc::unbounded_channel();
    let mut authorities = BTreeMap::new();
    let loopbacks = group["loopback_fakes"]
        .as_object()
        .expect("recorded loopbacks");
    for (name, fake) in loopbacks {
        let reply = &fake["replies"][0];
        let Some(path @ ("/v1/systemone" | "/alpha/decisions")) = reply["path"].as_str() else {
            continue;
        };
        let name = name.to_owned();
        let body = reply["body"].to_string();
        let status = reply["status"].as_u64().map_or(StatusCode::OK, |code| {
            StatusCode::from_u16(code.try_into().expect("HTTP status range"))
                .expect("valid HTTP status")
        });
        let responder_name = name.clone();
        let seen = seen.clone();
        let responder = Router::new().route(
            path,
            post(move |headers: HeaderMap, request: Bytes| async move {
                let content_type = headers
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok());
                let request: Value =
                    serde_json::from_slice(&request).expect("decision request JSON");
                seen.send((
                    responder_name,
                    json!({"content_type": content_type, "body": request}),
                ))
                .expect("test still collecting requests");
                (status, [(CONTENT_TYPE, "application/json")], body)
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind responder");
        authorities.insert(
            name,
            listener
                .local_addr()
                .expect("responder address")
                .to_string(),
        );
        tokio::spawn(async move {
            axum::serve(listener, responder)
                .await
                .expect("serve fixture")
        });
    }
    let mut active_values: Map<String, Value> = group["config"]
        .as_object()
        .expect("recorded group config")
        .iter()
        .filter(|(key, _)| key.starts_with("ai.decisions."))
        .map(|(key, value)| {
            let value = value
                .as_str()
                .and_then(|value| value.strip_prefix("@loopback:")?.strip_suffix('@'))
                .map_or_else(
                    || value.clone(),
                    |name| json!(format!("http://{}", authorities[name])),
                );
            (key.clone(), value)
        })
        .collect();
    active_values.extend(overrides);
    let host = LoopbackHost {
        client: Client::builder(TokioExecutor::new()).build_http(),
        authorities: authorities.into_values().collect(),
    };
    (decision_state(active_values, Arc::new(host)), requests)
}

fn decision_state(active_values: Map<String, Value>, host: Arc<dyn AiHost>) -> Arc<AiState> {
    let (_, config) = watch::channel(Some(decision_snapshot(41, active_values)));
    AiState::new(config, Arc::new(NoSecrets), host)
}

fn decision_snapshot(revision: i64, active_values: Map<String, Value>) -> Arc<AiConfigSnapshot> {
    let document = serde_json::from_value(json!({
        "active_values": active_values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("active state document");
    Arc::new(
        AiConfigSnapshot::from_active(ActiveState { revision, document }, "decision-type-routing")
            .expect("test decision configuration"),
    )
}

fn questions(recording: &Value, names: &[&str]) -> Vec<(String, Value)> {
    let questions = &recording["invocation"]["arguments"]["questions"];
    names
        .iter()
        .map(|name| ((*name).to_owned(), questions[*name].clone()))
        .collect()
}

fn expected_requests(recording: &Value) -> Vec<RecordedRequest> {
    let mut requests: Vec<_> = recording["side_effects"]
        .as_array()
        .expect("recorded side effects")
        .iter()
        .flat_map(|effect| effect["recorded"].as_array().expect("recorded requests"))
        .map(|request| {
            (
                request["fake"]
                    .as_str()
                    .expect("recorded responder")
                    .to_owned(),
                json!({"content_type": request["content_type"], "body": request["body"]}),
            )
        })
        .collect();
    requests.sort_by(|(left, _), (right, _)| left.cmp(right));
    requests
}

fn assert_provider_requests(
    mut requests: mpsc::UnboundedReceiver<RecordedRequest>,
    recording: &Value,
) {
    let mut actual = Vec::new();
    while let Ok(request) = requests.try_recv() {
        actual.push(request);
    }
    actual.sort_by(|(left, _), (right, _)| left.cmp(right));
    assert_eq!(
        actual,
        expected_requests(recording),
        "provider requests match the recording"
    );
}

#[tokio::test]
async fn decision_type_routing_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(TYPE_ROUTING).expect("v3 type-routing recording");
    let (ai, requests) = fixture(&recording).await;
    let arguments = &recording["invocation"]["arguments"];
    let questions = questions(&recording, &["selection", "binary", "ranking"]);
    let expected_answers = &recording["response"]["result"]["answers"];
    let expected: Vec<_> = questions
        .iter()
        .map(|(name, _)| (name.clone(), expected_answers[name].clone()))
        .collect();

    let answers = tokio::time::timeout(
        Duration::from_secs(5),
        gobby_ai::decisions::evaluate(&ai, &arguments["state"], &questions),
    )
    .await
    .expect("decision evaluation completed");
    assert_eq!(
        answers, expected,
        "answers must follow original question order"
    );

    assert_provider_requests(requests, &recording);
}

#[tokio::test]
async fn decision_partial_success_matches_recorded_contract() {
    let recording: Value =
        serde_json::from_str(PARTIAL_SUCCESS).expect("v3 partial-success recording");
    let (ai, requests) = fixture(&recording).await;
    let questions = questions(&recording, &["selection", "ranking"]);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        gobby_ai::decisions::evaluate_tool(
            &ai,
            &recording["invocation"]["arguments"]["state"],
            &questions,
        ),
    )
    .await
    .expect("decision evaluation completed");
    assert_eq!(
        result["answers"], recording["response"]["result"]["answers"],
        "the failed endpoint must affect only its own question"
    );
    assert_provider_requests(requests, &recording);
    assert_eq!(
        result["success"], recording["response"]["success"],
        "the tool succeeds when an endpoint answers"
    );
}

async fn replay_tool(recording: &Value, names: &[&str]) -> Value {
    let (ai, requests) = fixture(recording).await;
    let questions = questions(recording, names);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        gobby_ai::decisions::evaluate_tool(
            &ai,
            &recording["invocation"]["arguments"]["state"],
            &questions,
        ),
    )
    .await
    .expect("decision evaluation completed");
    assert_provider_requests(requests, recording);
    result
}

#[tokio::test]
async fn decision_openrouter_choice_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_openrouter_choice.json"
    ))
    .expect("v3 OpenRouter choice recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result["success"], recording["response"]["success"]);
    assert_eq!(
        result["answers"],
        recording["response"]["result"]["answers"]
    );
}

async fn replay_box(mut recording: Value, names: &[&str]) -> Value {
    let _checkout = materialize_box(&mut recording, names);
    replay_tool(&recording, names).await
}

fn materialize_box(recording: &mut Value, names: &[&str]) -> tempfile::TempDir {
    let checkout = tempfile::tempdir().expect("synthetic image directory");
    for file in recording["seed"]
        .as_array()
        .expect("recorded fixture seeds")
        .iter()
        .filter_map(|seed| seed.get("file"))
    {
        let path = file["path"].as_str().expect("synthetic image filename");
        let content = file["content_base64"].as_str().expect("image fixture data");
        std::fs::write(
            checkout.path().join(path),
            STANDARD.decode(content).expect("valid base64 fixture"),
        )
        .expect("write synthetic image");
    }
    for name in names {
        let image_path = &mut recording["invocation"]["arguments"]["questions"][name]["image_path"];
        let path = image_path
            .as_str()
            .and_then(|value| value.strip_prefix("@checkout@/"))
            .expect("recorded checkout-relative image");
        *image_path = json!(checkout.path().join(path));
    }
    checkout
}

#[tokio::test]
async fn decision_openrouter_box_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_box.json"
    ))
    .expect("v3 Box recording");
    let expected = json!({
        "success": recording["response"]["success"],
        "answers": recording["response"]["result"]["answers"],
    });
    assert_eq!(replay_box(recording, &["logo", "button"]).await, expected);
}

#[tokio::test]
async fn decision_openrouter_box_dimensions_match_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_box_dimensions.json"
    ))
    .expect("v3 Box dimension refusal recording");
    let expected = recording["response"].clone();
    assert_eq!(replay_box(recording, &["logo"]).await, expected);
}

#[tokio::test]
async fn decision_equal_endpoints_match_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_equal_endpoints.json"
    ))
    .expect("v3 equal-endpoints recording");
    let result = replay_tool(&recording, &["selection", "binary"]).await;
    assert_eq!(result["success"], recording["response"]["success"]);
    assert_eq!(
        result["answers"],
        recording["response"]["result"]["answers"]
    );
}

#[tokio::test]
async fn decision_unrouted_type_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_unrouted_type.json"
    ))
    .expect("v3 unrouted-type recording");
    let result = replay_tool(&recording, &["selection", "binary", "ranking"]).await;
    assert_eq!(result["success"], recording["response"]["success"]);
    assert_eq!(
        result["answers"], recording["response"]["result"]["answers"],
        "the unrouted question reports its own type-specific failure"
    );
}

#[tokio::test]
async fn decision_all_failed_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_all_failed.json"
    ))
    .expect("v3 all-failed recording");
    let result = replay_tool(&recording, &["ranking"]).await;
    assert_eq!(result["answers"], recording["response"]["answers"]);
    assert_eq!(result["success"], recording["response"]["success"]);
    assert_eq!(
        result, recording["response"],
        "an all-failed call reports the first question's failure at the top level"
    );
}

#[tokio::test]
async fn decision_request_limits_match_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_request_limits.json"
    ))
    .expect("v3 request-limits recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_utf8_byte_limit_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_utf8_byte_limit.json"
    ))
    .expect("v3 UTF-8 byte-limit recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_truncation_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_truncation.json"
    ))
    .expect("v3 truncation recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_invalid_answers_match_recorded_contract() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_invalid_answers.json"
    ))
    .expect("v3 invalid-answers recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(
        result, recording["response"],
        "report the specific validation failure for the invalid answer"
    );
}

#[tokio::test]
async fn decision_retries_http_429_as_recorded() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_retry_429.json"
    ))
    .expect("v3 HTTP 429 retry recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_retries_http_503_as_recorded() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_retry_503.json"
    ))
    .expect("v3 HTTP 503 retry recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_does_not_retry_http_400() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_nonretry_400.json"
    ))
    .expect("v3 HTTP 400 non-retry recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_does_not_retry_http_413() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_nonretry_413.json"
    ))
    .expect("v3 HTTP 413 non-retry recording");
    let result = replay_tool(&recording, &["selection"]).await;
    assert_eq!(result, recording["response"]);
}

#[tokio::test]
async fn decision_cooldown_refuses_the_next_request_as_recorded() {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_decisions_cooldown.json"
    ))
    .expect("v3 cooldown recording");
    let (ai, mut requests) = fixture(&recording).await;
    let state = &recording["invocation"]["arguments"]["state"];
    let questions = questions(&recording, &["selection"]);

    let first = gobby_ai::decisions::evaluate_tool(&ai, state, &questions).await;
    assert_eq!(first["reason"], "http_status");
    assert_eq!(first["detail"], "HTTP 413");
    assert_eq!(
        requests
            .try_recv()
            .expect("the seed reaches the endpoint")
            .0,
        "decision"
    );

    let cooled = gobby_ai::decisions::evaluate_tool(&ai, state, &questions).await;
    assert_eq!(cooled, recording["response"]);
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(12)).await;
    tokio::time::resume();
    let reopened = gobby_ai::decisions::evaluate_tool(&ai, state, &questions).await;
    assert_eq!(reopened["reason"], "http_status");
    assert_eq!(
        requests
            .try_recv()
            .expect("the expired window allows another dial")
            .0,
        "decision"
    );
}

struct DelayedRetryHost {
    attempts: AtomicUsize,
}

impl AiHost for DelayedRetryHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            assert_eq!(request.url, "http://decision.test/v1/systemone");
            self.attempts.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(HostResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                headers: HeaderMap::new(),
                body: Bytes::new(),
            })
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

#[tokio::test(start_paused = true)]
async fn decision_deadline_includes_requests_and_retry_backoff() {
    let host = Arc::new(DelayedRetryHost {
        attempts: AtomicUsize::new(0),
    });
    let values: Map<String, Value> = serde_json::from_value(json!({
        "ai.decisions.api_base": "http://decision.test",
        "ai.decisions.model": "synthetic-decision-model",
        "ai.decisions.timeout_seconds": 0.3,
    }))
    .expect("synthetic endpoint values");
    let ai = decision_state(values, host.clone());
    let questions = [(
        "ready".to_owned(),
        json!({"type": "noul", "instructions": "Check readiness."}),
    )];

    let result = gobby_ai::decisions::evaluate_tool(&ai, &json!({}), &questions).await;

    // 120 ms + 100 ms backoff + 120 ms would exceed one 300 ms budget.
    assert_eq!(result["reason"], "timeout");
    assert_eq!(result["detail"], "no answer within 0.3s");
    assert_eq!(host.attempts.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn decision_cooldown_survives_consumer_policy_edits() {
    let host = Arc::new(DelayedRetryHost {
        attempts: AtomicUsize::new(0),
    });
    let mut values: Map<String, Value> = serde_json::from_value(json!({
        "ai.decisions.api_base": "http://decision.test",
        "ai.decisions.model": "synthetic-decision-model",
        "ai.decisions.timeout_seconds": 2,
        "ai.decisions.failure_cooldown_seconds": 12,
        "ai.decisions.tool_rerank.min_probability": 0.2,
    }))
    .expect("synthetic endpoint and consumer settings");
    let (publisher, config) = watch::channel(Some(decision_snapshot(1, values.clone())));
    let ai = AiState::new(config, Arc::new(NoSecrets), host.clone());
    let questions = [(
        "ready".to_owned(),
        json!({"type": "noul", "instructions": "Check readiness."}),
    )];
    let state = json!({});

    let first = gobby_ai::decisions::evaluate_tool(&ai, &state, &questions).await;
    assert_eq!(first["reason"], "http_status");
    assert_eq!(host.attempts.load(Ordering::Relaxed), 3);

    values.insert(
        "ai.decisions.tool_rerank.min_probability".into(),
        json!(0.8),
    );
    publisher.send_replace(Some(decision_snapshot(2, values.clone())));
    let unchanged_endpoint = gobby_ai::decisions::evaluate_tool(&ai, &state, &questions).await;
    assert_eq!(unchanged_endpoint["reason"], "cooldown");
    assert_eq!(host.attempts.load(Ordering::Relaxed), 3);

    values.insert("ai.decisions.model".into(), json!("other-decision-model"));
    publisher.send_replace(Some(decision_snapshot(3, values)));
    let changed_endpoint = gobby_ai::decisions::evaluate_tool(&ai, &state, &questions).await;
    assert_eq!(changed_endpoint["reason"], "http_status");
    assert_eq!(host.attempts.load(Ordering::Relaxed), 6);
}
