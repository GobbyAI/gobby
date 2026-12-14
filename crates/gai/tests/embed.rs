//! In-process replay of ordinary embedding generation contracts.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use bytes::Bytes;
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
use tokio::time::Instant;
use tower_service::Service;

const ORIGIN: &str = "http://127.0.0.1:9";
const ENDPOINT: &str = "http://127.0.0.1:9/v1";

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("ordinary fixtures do not open secrets")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("ordinary fixtures do not resolve secrets")
    }
}

struct ScriptedHost {
    replies: Mutex<VecDeque<(StatusCode, Bytes)>>,
    calls: Mutex<Vec<(Instant, Value)>>,
}

impl ScriptedHost {
    fn new(replies: impl IntoIterator<Item = (StatusCode, Bytes)>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, v)| v.clone())
            .collect()
    }
}

impl AiHost for ScriptedHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let path = request
                .url
                .strip_prefix(ORIGIN)
                .expect("synthetic provider origin");
            self.calls.lock().unwrap().push((
                Instant::now(),
                json!({
                    "fake": "embed",
                    "method": request.method.as_str(),
                    "path": path,
                    "query": {},
                    "content_type": request.headers[header::CONTENT_TYPE].to_str().unwrap(),
                    "body": serde_json::from_slice::<Value>(&request.body).unwrap(),
                }),
            ));
            // Allow overlapping requests to exercise the in-flight cache entry.
            tokio::task::yield_now().await;
            let (status, body) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted call");
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            Ok(HostResponse {
                status,
                headers,
                body,
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("ordinary provider fixtures do not launch processes")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, high: f64) -> f64 {
        (low + high) / 2.0
    }
}

fn snapshot(values: Value, revision: i64) -> Arc<AiConfigSnapshot> {
    Arc::new(
        AiConfigSnapshot::from_active(
            ActiveState {
                revision,
                document: serde_json::from_value(json!({
                    "desired_values": {}, "active_values": values, "desired_overrides": {},
                    "pending_restart_keys": [], "failed_live_keys": {},
                    "desired_bindings": {}, "active_bindings": {},
                }))
                .expect("fixture active state"),
            },
            "embedding-generation-fixture",
        )
        .expect("valid synthetic embedding config"),
    )
}

fn configured_values() -> Value {
    json!({"ai.embeddings.api_base": ENDPOINT, "ai.embeddings.model": "synthetic-embed", "ai.embeddings.dim": 2})
}

type ConfigTx = watch::Sender<Option<Arc<AiConfigSnapshot>>>;

fn router(
    config: Option<Value>,
    replies: impl IntoIterator<Item = (StatusCode, Bytes)>,
) -> (Router, Arc<ScriptedHost>, ConfigTx) {
    let (tx, rx) = watch::channel(config.map(|v| snapshot(v, 1)));
    let host = Arc::new(ScriptedHost::new(replies));
    let state = AiState::new(rx, Arc::new(NoSecrets), host.clone());
    (handlers(state), host, tx)
}

fn reply(status: StatusCode, value: Value) -> (StatusCode, Bytes) {
    (status, Bytes::from(value.to_string()))
}

fn data(rows: Value) -> (StatusCode, Bytes) {
    reply(
        StatusCode::OK,
        json!({"object": "list", "model": "synthetic-embed", "data": rows, "usage": {"prompt_tokens": 1, "total_tokens": 1}}),
    )
}

fn single() -> (StatusCode, Bytes) {
    // float32 little-endian 0.25, 0.5 encoded as base64.
    data(json!([{"object": "embedding", "index": 0, "embedding": "AACAPgAAAD8="}]))
}

fn pair() -> (StatusCode, Bytes) {
    // Reverse provider order, mix base64 and JSON list representations.
    data(json!([
        {"object": "embedding", "index": 1, "embedding": [0.75, 1.0]},
        {"object": "embedding", "index": 0, "embedding": "AACAPgAAAD8="},
    ]))
}

async fn request(mut router: Router, body: impl Into<Body>) -> (StatusCode, HeaderMap, Bytes) {
    let req = Request::post("/api/embeddings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .unwrap();
    let response = Service::call(&mut router, req).await.unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 1024 * 1024).await.unwrap(),
    )
}

async fn assert_response(router: Router, body: &Value, expected: &Value, context: &str) {
    let (status, headers, bytes) = request(router, body.to_string()).await;
    assert_eq!(
        u64::from(status.as_u16()),
        expected["status"].as_u64().unwrap(),
        "{context}"
    );
    assert_eq!(
        headers[header::CONTENT_TYPE].to_str().unwrap(),
        expected["headers"]["content-type"].as_str().unwrap(),
        "{context}"
    );
    let actual: Value = serde_json::from_slice(&bytes).expect("JSON reply");
    assert_eq!(actual, expected["body"], "{context}");
}

async fn replay(
    fixture: &str,
    config: Option<Value>,
    replies: impl IntoIterator<Item = (StatusCode, Bytes)>,
    native_detail: Option<&str>,
) {
    let mut case: Value = serde_json::from_str(fixture).expect("recorded HTTP case");
    if let Some(native_detail) = native_detail {
        assert!(
            case["response"]["body"]["detail"]
                .as_str()
                .unwrap()
                .starts_with(native_detail)
        );
        case["response"]["body"]["detail"] = json!(native_detail);
    }
    if let Some(sample) = case["normalizers"]["/response/body/detail"]["sample"].as_str() {
        case["response"]["body"]["detail"] = json!(
            case["response"]["body"]["detail"]
                .as_str()
                .unwrap()
                .replace("@pattern@", sample)
        );
    }
    let (app, host, _tx) = router(config, replies);
    assert_response(
        app,
        &case["request"]["body"],
        &case["response"],
        case["name"].as_str().unwrap(),
    )
    .await;
    let expected = case["side_effects"][0]["recorded"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        host.recorded(),
        expected,
        "provider calls for {}",
        case["name"]
    );
}

fn envelope(status: u16, body: Value) -> Value {
    json!({"status": status, "headers": {"content-type": "application/json"}, "body": body})
}

#[tokio::test]
async fn embed_matches_python() {
    for (fixture, replies) in [
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_string.json"),
            vec![single()],
        ),
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_default_model.json"),
            vec![pair()],
        ),
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_list_reorder.json"),
            vec![pair()],
        ),
        (
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_embeddings_query_prefix_nomic.json"
            ),
            vec![pair()],
        ),
    ] {
        replay(fixture, Some(configured_values()), replies, None).await;
    }
    let (app, host, _tx) = router(Some(configured_values()), []);
    assert_response(
        app,
        &json!({"input": []}),
        &envelope(
            200,
            json!({"embeddings": [], "model": "synthetic-embed", "dim": 2}),
        ),
        "empty input list",
    )
    .await;
    assert!(host.recorded().is_empty());
    let mut config = configured_values();
    config["ai.embeddings.query_prefix"] = json!("custom query: ");
    let (app, host, _tx) = router(Some(config), [single(), single()]);
    let expected = envelope(
        200,
        json!({"embeddings":[[0.25,0.5]],"model":"synthetic-nomic-embed","dim":2}),
    );
    for (is_query, prefix) in [(true, "custom query: "), (false, "search_document: ")] {
        assert_response(
            app.clone(),
            &json!({"input":"sample", "is_query":is_query, "model":"synthetic-nomic-embed"}),
            &expected,
            "model-specific prefix",
        )
        .await;
        assert_eq!(
            host.recorded().last().unwrap()["body"]["input"],
            json!([format!("{prefix}sample")])
        );
    }
    assert_eq!(host.recorded().len(), 2);
}

#[tokio::test]
async fn embed_errors_match_python() {
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_no_config.json"),
        Some(json!({})),
        [],
        None,
    )
    .await;
    replay(
        include_str!(
            "../../../tests/contracts/v3/catalog_ai_embeddings_capability_unavailable.json"
        ),
        Some(json!({"ai.embeddings.model": "text-embedding-3-small"})),
        [],
        None,
    )
    .await;
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_count_mismatch.json"),
        Some(configured_values()),
        [pair()],
        None,
    )
    .await;
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_provider_400.json"),
        Some(configured_values()),
        [reply(
            StatusCode::BAD_REQUEST,
            json!({"error": {"message": "synthetic bad request", "type": "invalid_request_error"}}),
        )],
        Some("Embedding generation failed: Error code: 400"),
    )
    .await;
    for (rows, detail) in [
        (
            json!([]),
            format!(
                "Embedding API returned empty result for model=synthetic-embed, api_base={ENDPOINT}"
            ),
        ),
        (
            json!([{"index":0,"embedding":[]}]),
            format!(
                "Embedding API returned an empty vector: model=synthetic-embed, api_base={ENDPOINT}, index=0"
            ),
        ),
        (
            json!([{"index":0,"embedding":[0.25]}]),
            format!(
                "Embedding dimension mismatch: model=synthetic-embed, api_base={ENDPOINT}, expected_dim=2, index=0, actual_dim=1"
            ),
        ),
    ] {
        let (app, host, _tx) = router(Some(configured_values()), [data(rows)]);
        assert_response(
            app,
            &json!({"input":"sample"}),
            &envelope(400, json!({"detail": detail})),
            "provider shape",
        )
        .await;
        assert_eq!(host.recorded().len(), 1);
    }
    let (app, host, _tx) = router(None, []);
    assert_response(
        app,
        &json!({"input":"hello"}),
        &envelope(503, json!({"detail":"Daemon config not found"})),
        "absent snapshot",
    )
    .await;
    assert!(host.recorded().is_empty());
    let (app, host, _tx) = router(Some(configured_values()), []);
    let (status, _, _) = request(app, "{}").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "missing input");
    assert!(host.recorded().is_empty());
}

#[tokio::test]
async fn embedding_index_equality_matches_python() {
    for index in [json!(1.0), json!(true)] {
        let (app, host, _tx) = router(
            Some(configured_values()),
            [data(json!([
                {"index": index, "embedding": [0.75, 1.0]},
                {"index": 0, "embedding": [0.25, 0.5]},
            ]))],
        );
        assert_response(
            app,
            &json!({"input":["one","two"]}),
            &envelope(
                200,
                json!({"embeddings": [[0.25,0.5],[0.75,1.0]], "model":"synthetic-embed", "dim":2}),
            ),
            "numeric index equality",
        )
        .await;
        assert_eq!(host.recorded().len(), 1);
    }
}

#[tokio::test]
async fn embed_rejects_non_numeric_vector_element() {
    let malformed = format!(
        "Embedding API returned malformed result for model=synthetic-embed, api_base={ENDPOINT}"
    );
    for element in ["\"text\"", "null", "true", "[1]", "NaN", "1e999"] {
        let wire = format!("{{\"data\":[{{\"index\":0,\"embedding\":[0.25,{element}]}}]}}");
        let (app, host, _tx) = router(
            Some(configured_values()),
            [(StatusCode::OK, Bytes::from(wire)), single()],
        );
        let input = json!({"input":"ordinary sample"});
        assert_response(
            app.clone(),
            &input,
            &envelope(400, json!({"detail":malformed})),
            "malformed vector",
        )
        .await;
        assert_response(
            app,
            &input,
            &envelope(
                200,
                json!({"embeddings":[[0.25,0.5]],"model":"synthetic-embed","dim":2}),
            ),
            "malformed result is not cached",
        )
        .await;
        assert_eq!(host.recorded().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn embed_cache_and_rate_limit_match_python() {
    replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_embeddings_rate_limit_once.json"),
        Some(configured_values()),
        [
            reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error":{"message":"synthetic rate limit"}}),
            ),
            single(),
        ],
        None,
    )
    .await;
    let (app, host, _tx) = router(
        Some(configured_values()),
        (0..18).map(|_| {
            reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error":{"message":"synthetic rate limit"}}),
            )
        }),
    );
    assert_response(
        app,
        &json!({"input":"rate limited"}),
        &envelope(
            400,
            json!({"detail":"Rate limit exceeded after 6 attempts: Error code: 429"}),
        ),
        "six attempts",
    )
    .await;
    {
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 18);
        let intervals: Vec<_> = calls
            .windows(2)
            .map(|window| window[1].0.duration_since(window[0].0))
            .collect();
        // Each of six application attempts contains the SDK's two retries.
        // The scripted jitter midpoint is .875 for SDK and 1.0 for application.
        let mut expected = Vec::new();
        for attempt in 0..6 {
            expected.extend([Duration::from_micros(437_500), Duration::from_millis(875)]);
            if attempt < 5 {
                expected.push(Duration::from_secs(1 << attempt));
            }
        }
        assert_eq!(intervals.len(), expected.len());
        for (actual, expected) in intervals.into_iter().zip(expected) {
            // Tokio's timer wheel has millisecond granularity.
            assert!(
                actual.abs_diff(expected) <= Duration::from_millis(1),
                "retry interval {actual:?} vs {expected:?}"
            );
        }
    }
    let (app, host, tx) = router(
        Some(configured_values()),
        [
            single(),
            single(),
            single(),
            single(),
            data(json!([{"index":0,"embedding":[0.25,0.5,0.75]}])),
            single(),
        ],
    );
    let expected = envelope(
        200,
        json!({"embeddings":[[0.25,0.5]],"model":"synthetic-embed","dim":2}),
    );
    let input = json!({"input":"coalesced"});
    tokio::join!(
        assert_response(app.clone(), &input, &expected, "coalesced 1"),
        assert_response(app.clone(), &input, &expected, "coalesced 2"),
    );
    assert_eq!(host.recorded().len(), 1);
    assert_response(app.clone(), &input, &expected, "warm hit").await;
    assert_eq!(host.recorded().len(), 1);
    assert_response(
        app.clone(),
        &json!({"input":"other text"}),
        &expected,
        "different text",
    )
    .await;
    assert_eq!(host.recorded().len(), 2);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_response(app.clone(), &input, &expected, "expired hit").await;
    assert_eq!(host.recorded().len(), 3);
    assert_response(
        app.clone(),
        &json!({"input":"coalesced", "model":"other-model"}),
        &envelope(
            200,
            json!({"embeddings":[[0.25,0.5]],"model":"other-model","dim":2}),
        ),
        "different model",
    )
    .await;
    assert_eq!(host.recorded().len(), 4);
    let mut config = configured_values();
    config["ai.embeddings.dim"] = json!(3);
    tx.send(Some(snapshot(config, 2))).unwrap();
    assert_response(
        app.clone(),
        &input,
        &envelope(
            200,
            json!({"embeddings":[[0.25,0.5,0.75]],"model":"synthetic-embed","dim":3}),
        ),
        "changed dimension refetched",
    )
    .await;
    assert_eq!(host.recorded().len(), 5);
    let mut config = configured_values();
    config["ai.embeddings.api_base"] = json!("http://127.0.0.1:9/other");
    tx.send(Some(snapshot(config, 3))).unwrap();
    assert_response(app, &input, &expected, "changed endpoint").await;
    assert_eq!(host.recorded().len(), 6);
    assert_eq!(host.recorded()[5]["path"], "/other/embeddings");
    let (app, host, _tx) = router(Some(configured_values()), [pair()]);
    assert_response(
        app,
        &json!({"input":["first","second","first"]}),
        &envelope(200, json!({"embeddings":[[0.25,0.5],[0.75,1.0],[0.25,0.5]],"model":"synthetic-embed","dim":2})),
        "same-batch duplicate mapping",
    ).await;
    assert_eq!(host.recorded().len(), 1);
    assert_eq!(
        host.recorded()[0]["body"]["input"],
        json!(["first", "second"])
    );
}

#[tokio::test]
async fn embed_refuses_a_body_over_the_limit() {
    let (app, host, _tx) = router(None, []);
    const LIMIT: usize = 16 * 1024 * 1024;
    let mut body = br#"{"input":[]}"#.to_vec();
    body.resize(LIMIT, b' ');
    let mut over = body.clone();
    over.push(b' ');
    let (status, _, _) = request(app.clone(), over).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _, _) = request(app, body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(host.recorded().is_empty());
}
