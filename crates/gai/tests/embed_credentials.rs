//! Credential handling of embedding generation: provider text, URL parts and keys stay out
//! of replies, and keys reach only the selected endpoint.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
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
use tower_service::Service;

const DEPLOYMENT: &str = "embedding-credential-fixture";
const KEY_NAME: &str = "ai.embeddings.api_key";
const KEY_REF: &str = "$secret:embedding-credential-fixture";
const SEAL: &str = "fixture-seal";
const KEY: &str = "fixture-key-sentinel";
const PROVIDER_TEXT: &str = "fixture-provider-sentinel";
const QUERY: &str = "fixture-query-sentinel";
const FRAGMENT: &str = "fixture-fragment-sentinel";
const TRANSPORT_TEXT: &str = "fixture-transport-sentinel";
const ORIGIN: &str = "http://127.0.0.1:9";
const OTHER_ORIGIN: &str = "http://127.0.0.2:9";
const BASE: &str = "http://127.0.0.1:9/v1";
const MODEL: &str = "synthetic-embed";

/// Opens the one fixture seal to `plaintext` and counts every secret read.
struct Secrets {
    plaintext: &'static str,
    reads: AtomicUsize,
}

impl Secrets {
    fn new(plaintext: &'static str) -> Arc<Self> {
        Arc::new(Self {
            plaintext,
            reads: AtomicUsize::new(0),
        })
    }
}

impl SecretSource for Secrets {
    fn open_sealed<'a>(
        &'a self,
        sealed: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        assert_eq!(sealed, SEAL);
        assert_eq!(
            aad,
            format!("config-binding:{DEPLOYMENT}:{KEY_NAME}:fp-fixture").as_bytes()
        );
        let plaintext = self.plaintext.as_bytes().to_vec();
        Box::pin(async move { Ok(plaintext) })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        panic!("embedding keys resolve only through their sealed binding")
    }
}

#[derive(Clone, Debug)]
struct Call {
    method: Method,
    url: String,
    authorization: Option<String>,
    body: Bytes,
}

type Reply = Result<(StatusCode, HeaderMap, Bytes), TransportError>;

/// Answers each request from `script` by call number, the last entry repeating, and
/// records the method, full URL, Authorization header and body of every request.
struct Host {
    script: Mutex<VecDeque<Box<dyn Fn() -> Reply + Send>>>,
    calls: Mutex<Vec<Call>>,
}

impl Host {
    fn new(script: Vec<Box<dyn Fn() -> Reply + Send>>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl AiHost for Host {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.calls.lock().unwrap().push(Call {
            method: request.method.clone(),
            url: request.url.clone(),
            authorization: request
                .headers
                .get(header::AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_owned()),
            body: request.body.clone(),
        });
        let reply = {
            let mut script = self.script.lock().unwrap();
            let reply = script.front().expect("scripted reply")();
            if script.len() > 1 {
                script.pop_front();
            }
            reply
        };
        Box::pin(async move {
            reply.map(|(status, headers, body)| HostResponse {
                status,
                headers,
                body,
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("embedding generation on this endpoint launches no process")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn json_reply(status: StatusCode, body: Value) -> Box<dyn Fn() -> Reply + Send> {
    Box::new(move || {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Ok((status, headers, Bytes::from(body.to_string())))
    })
}

fn rows(rows: Value) -> Box<dyn Fn() -> Reply + Send> {
    json_reply(StatusCode::OK, json!({"object": "list", "data": rows}))
}

fn ok() -> Box<dyn Fn() -> Reply + Send> {
    rows(json!([{"object": "embedding", "index": 0, "embedding": [0.25, 0.5]}]))
}

fn redirect(status: StatusCode, location: &'static str) -> Box<dyn Fn() -> Reply + Send> {
    Box::new(move || {
        let mut headers = HeaderMap::new();
        headers.insert(header::LOCATION, HeaderValue::from_static(location));
        Ok((status, headers, Bytes::new()))
    })
}

fn failure(error: fn() -> TransportError) -> Box<dyn Fn() -> Reply + Send> {
    Box::new(move || Err(error()))
}

fn provider_error(status: StatusCode) -> Box<dyn Fn() -> Reply + Send> {
    json_reply(
        status,
        json!({"error": {"message": format!("{PROVIDER_TEXT} {KEY}"), "type": "fixture"}}),
    )
}

/// An embeddings config whose key is a sealed binding of the fixture seal.
fn sealed(values: Value) -> (Value, Value) {
    let mut values = values;
    values[KEY_NAME] = json!(KEY_REF);
    let bindings =
        json!({(KEY_NAME): {"reference": KEY_REF, "fingerprint": "fp-fixture", "sealed": SEAL}});
    (values, bindings)
}

fn snapshot((values, bindings): (Value, Value)) -> Arc<AiConfigSnapshot> {
    Arc::new(
        AiConfigSnapshot::from_active(
            ActiveState {
                revision: 1,
                document: serde_json::from_value(json!({
                    "desired_values": {}, "active_values": values, "desired_overrides": {},
                    "pending_restart_keys": [], "failed_live_keys": {},
                    "desired_bindings": {}, "active_bindings": bindings,
                }))
                .expect("fixture active state"),
            },
            DEPLOYMENT,
        )
        .expect("valid synthetic embedding config"),
    )
}

fn local(api_base: &str) -> (Value, Value) {
    sealed(json!({
        "ai.embeddings.api_base": api_base,
        "ai.embeddings.model": MODEL,
        "ai.embeddings.dim": 2,
    }))
}

fn router(
    config: (Value, Value),
    secrets: Arc<Secrets>,
    script: Vec<Box<dyn Fn() -> Reply + Send>>,
) -> (Router, Arc<Host>) {
    // A watch receiver keeps the last value after its sender is dropped.
    let (_, rx) = watch::channel(Some(snapshot(config)));
    let host = Host::new(script);
    (handlers(AiState::new(rx, secrets, host.clone())), host)
}

async fn post(mut router: Router, body: impl Into<Body>) -> (StatusCode, String) {
    let request = Request::post("/api/embeddings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .unwrap();
    let response = Service::call(&mut router, request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn assert_clean(text: &str, context: &str) {
    for sentinel in [KEY, PROVIDER_TEXT, QUERY, FRAGMENT, TRANSPORT_TEXT, SEAL] {
        assert!(
            !text.contains(sentinel),
            "{context}: reply published {sentinel}"
        );
    }
}

async fn assert_detail(
    config: (Value, Value),
    secrets: Arc<Secrets>,
    script: Vec<Box<dyn Fn() -> Reply + Send>>,
    input: Value,
    expected: (StatusCode, &str),
    context: &str,
) -> Arc<Host> {
    let (app, host) = router(config, secrets, script);
    let (status, text) = post(app, json!({"input": input}).to_string()).await;
    assert_clean(&text, context);
    assert_eq!(status, expected.0, "{context}: {text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body, json!({"detail": expected.1}), "{context}");
    for call in host.calls() {
        assert!(
            call.url.starts_with(ORIGIN),
            "{context}: request left the endpoint"
        );
    }
    host
}

/// S4 rows 1, 2, 4 and 6 to 14. Rows 3 and 5 need a successful recovery or reload and
/// are pinned with readiness (red 11).
#[tokio::test(start_paused = true)]
async fn embed_errors_drop_provider_text_and_url_credentials() {
    let tainted = format!("{BASE}?token={QUERY}#{FRAGMENT}");
    let bad = StatusCode::BAD_REQUEST;
    let cases: Vec<(&str, Vec<Box<dyn Fn() -> Reply + Send>>, Value, String)> = vec![
        (
            "row 1",
            vec![provider_error(StatusCode::UNAUTHORIZED)],
            json!("sample"),
            "Authentication failed: Error code: 401".into(),
        ),
        (
            "row 2 status",
            vec![provider_error(StatusCode::INTERNAL_SERVER_ERROR)],
            json!("sample"),
            "Embedding generation failed: Error code: 500".into(),
        ),
        (
            "row 2 connection",
            vec![failure(|| TransportError::Connect(TRANSPORT_TEXT.into()))],
            json!("sample"),
            "Embedding generation failed: Connection error.".into(),
        ),
        (
            "row 2 other transport",
            vec![failure(|| TransportError::Other(TRANSPORT_TEXT.into()))],
            json!("sample"),
            "Embedding generation failed: Connection error.".into(),
        ),
        (
            "row 2 timeout",
            vec![failure(|| TransportError::Timeout)],
            json!("sample"),
            "Embedding generation failed: Request timed out.".into(),
        ),
        (
            "row 4",
            vec![provider_error(StatusCode::NOT_FOUND)],
            json!("sample"),
            "Model not found: Error code: 404".into(),
        ),
        (
            "row 6",
            vec![provider_error(StatusCode::TOO_MANY_REQUESTS)],
            json!("sample"),
            "Rate limit exceeded after 6 attempts: Error code: 429".into(),
        ),
        (
            "row 9",
            vec![rows(
                json!([{"object": "embedding", "index": 0, "embedding": [0.25, PROVIDER_TEXT]}]),
            )],
            json!("sample"),
            format!("Embedding API returned malformed result for model={MODEL}, api_base={BASE}"),
        ),
        (
            "row 10",
            vec![rows(json!([]))],
            json!("sample"),
            format!("Embedding API returned empty result for model={MODEL}, api_base={BASE}"),
        ),
        (
            "row 11",
            vec![ok()],
            json!(["one", "two"]),
            format!(
                "Embedding API returned an unexpected number of results: model={MODEL}, api_base={BASE}, expected=2, actual=1"
            ),
        ),
        (
            "row 12",
            vec![rows(json!([
                {"object": "embedding", "index": format!("{PROVIDER_TEXT}-a"), "embedding": [0.25, 0.5]},
                {"object": "embedding", "index": format!("{PROVIDER_TEXT}-b"), "embedding": [0.75, 1.0]},
            ]))],
            json!(["one", "two"]),
            format!(
                "Embedding API returned invalid result indices: model={MODEL}, api_base={BASE}, expected=[0, 1], actual=[omitted]"
            ),
        ),
        (
            "row 13",
            vec![rows(
                json!([{"object": "embedding", "index": 0, "embedding": []}]),
            )],
            json!("sample"),
            format!(
                "Embedding API returned an empty vector: model={MODEL}, api_base={BASE}, index=0"
            ),
        ),
        (
            "row 14",
            vec![rows(
                json!([{"object": "embedding", "index": 0, "embedding": [0.25]}]),
            )],
            json!("sample"),
            format!(
                "Embedding dimension mismatch: model={MODEL}, api_base={BASE}, expected_dim=2, index=0, actual_dim=1"
            ),
        ),
    ];
    for (context, script, input, detail) in cases {
        let host = assert_detail(
            local(&tainted),
            Secrets::new(KEY),
            script,
            input,
            (bad, detail.as_str()),
            context,
        )
        .await;
        assert!(!host.calls().is_empty(), "{context}: no provider call");
    }

    // Row 7: a requested model outside the OpenAI cloud set needs an API base.
    let cloud = sealed(json!({
        "ai.embeddings.model": "text-embedding-3-small",
        "ai.embeddings.dim": 1536,
    }));
    let (app, host) = router(cloud.clone(), Secrets::new(KEY), vec![ok()]);
    let (status, text) = post(
        app,
        json!({"input": "sample", "model": "synthetic-local-embed"}).to_string(),
    )
    .await;
    assert_clean(&text, "row 7");
    assert_eq!(status, bad);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"detail": "Embedding provider unavailable: local or OpenAI-compatible embedding models require an embedding API base (model=synthetic-local-embed, api_base=None, api_key=[set])"})
    );
    assert!(host.calls().is_empty(), "row 7 sent a request");

    // Row 8: the binding is present but opens to an empty key.
    let (app, host) = router(cloud, Secrets::new(""), vec![ok()]);
    let (status, text) = post(app, json!({"input": "sample"}).to_string()).await;
    assert_eq!(status, bad);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"detail": "Embedding provider unavailable: OpenAI cloud embeddings require an embedding API key (model=text-embedding-3-small, api_base=None, api_key=[not set])"})
    );
    assert!(host.calls().is_empty(), "row 8 sent a request");
}

// Paused: the SDK's connection-error retries back off between redirect-loop attempts.
#[tokio::test(start_paused = true)]
async fn embedding_transport_keeps_credentials_on_selected_endpoint() {
    let bearer = format!("Bearer {KEY}");
    let sample = json!({"input": "sample"}).to_string();

    // Explicit key on a local endpoint.
    let (app, host) = router(local(BASE), Secrets::new(KEY), vec![ok()]);
    assert_eq!(post(app, sample.clone()).await.0, StatusCode::OK);
    let calls = host.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, Method::POST);
    assert_eq!(calls[0].url, format!("{BASE}/embeddings"));
    assert_eq!(calls[0].authorization.as_deref(), Some(bearer.as_str()));

    // A local endpoint without a key sends Python's placeholder.
    let keyless = (
        json!({"ai.embeddings.api_base": BASE, "ai.embeddings.model": MODEL, "ai.embeddings.dim": 2}),
        json!({}),
    );
    let (app, host) = router(keyless, Secrets::new(KEY), vec![ok()]);
    assert_eq!(post(app, sample.clone()).await.0, StatusCode::OK);
    assert_eq!(
        host.calls()[0].authorization.as_deref(),
        Some("Bearer unused")
    );

    // A predicate-gated cloud model with an explicit key reaches the OpenAI endpoint with
    // the provider-native model name.
    let cloud = sealed(json!({
        "ai.embeddings.model": "openai/text-embedding-3-small",
        "ai.embeddings.dim": 2,
    }));
    let (app, host) = router(cloud, Secrets::new(KEY), vec![ok()]);
    assert_eq!(post(app, sample.clone()).await.0, StatusCode::OK);
    let calls = host.calls();
    assert_eq!(calls[0].url, "https://api.openai.com/v1/embeddings");
    assert_eq!(calls[0].authorization.as_deref(), Some(bearer.as_str()));
    let body: Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(body["model"], "text-embedding-3-small");

    // An unresolved binding sends nothing anywhere and answers the generic failure.
    let unresolved = (
        json!({
            "ai.embeddings.api_base": BASE, "ai.embeddings.model": MODEL,
            "ai.embeddings.dim": 2, (KEY_NAME): KEY_REF,
        }),
        json!({(KEY_NAME): {"reference": KEY_REF, "fingerprint": "fp-fixture", "sealed": null}}),
    );
    let (app, host) = router(unresolved, Secrets::new(KEY), vec![ok()]);
    let (status, text) = post(app, sample.clone()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"detail": "Embedding generation failed"})
    );
    assert!(host.calls().is_empty(), "unresolved key sent a request");

    // Redirects, as the SDK's HTTPX client follows them.
    for (status, location, method, keeps_auth, keeps_body) in [
        (
            StatusCode::TEMPORARY_REDIRECT,
            "/v2/embeddings",
            Method::POST,
            true,
            true,
        ),
        (
            StatusCode::PERMANENT_REDIRECT,
            "http://127.0.0.2:9/v1/embeddings",
            Method::POST,
            false,
            true,
        ),
        (
            StatusCode::FOUND,
            "/v2/embeddings",
            Method::GET,
            true,
            false,
        ),
        (
            StatusCode::MOVED_PERMANENTLY,
            "http://127.0.0.2:9/v1/embeddings",
            Method::GET,
            false,
            false,
        ),
        (
            StatusCode::SEE_OTHER,
            "/v2/embeddings",
            Method::GET,
            true,
            false,
        ),
    ] {
        let (app, host) = router(
            local(BASE),
            Secrets::new(KEY),
            vec![redirect(status, location), ok()],
        );
        let (reply, text) = post(app, sample.clone()).await;
        assert_clean(&text, "redirect");
        assert_eq!(reply, StatusCode::OK, "{status}");
        let calls = host.calls();
        assert_eq!(calls.len(), 2, "{status}");
        let next = &calls[1];
        let expected_url = if location.starts_with('/') {
            format!("{ORIGIN}{location}")
        } else {
            location.to_owned()
        };
        assert_eq!(next.url, expected_url, "{status}");
        assert_eq!(next.method, method, "{status}");
        assert_eq!(
            next.authorization.as_deref(),
            keeps_auth.then_some(bearer.as_str()),
            "{status}: Authorization after redirect"
        );
        assert_eq!(
            !next.body.is_empty(),
            keeps_body,
            "{status}: body after redirect"
        );
    }

    // The same-host default-port upgrade from http to https keeps the key.
    let (app, host) = router(
        local("http://127.0.0.1/v1"),
        Secrets::new(KEY),
        vec![
            redirect(
                StatusCode::TEMPORARY_REDIRECT,
                "https://127.0.0.1/v1/embeddings",
            ),
            ok(),
        ],
    );
    assert_eq!(post(app, sample.clone()).await.0, StatusCode::OK);
    assert_eq!(
        host.calls()[1].authorization.as_deref(),
        Some(bearer.as_str()),
        "default-port https upgrade"
    );

    // A redirect loop is exhausted as a connection error and never leaves the endpoint's
    // two fixture origins.
    let (app, host) = router(
        local(BASE),
        Secrets::new(KEY),
        vec![redirect(StatusCode::TEMPORARY_REDIRECT, "/v1/embeddings")],
    );
    let (status, text) = post(app, sample).await;
    assert_clean(&text, "redirect loop");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"detail": "Embedding generation failed: Connection error."})
    );
    let calls = host.calls();
    assert!(calls.len() > 20, "redirect limit");
    assert!(
        calls
            .iter()
            .all(|call| call.url.starts_with(ORIGIN) || call.url.starts_with(OTHER_ORIGIN))
    );
}

#[tokio::test]
async fn embed_body_over_the_limit_reads_no_secret() {
    let secrets = Secrets::new(KEY);
    let (app, host) = router(local(BASE), secrets.clone(), vec![ok()]);
    let mut body = br#"{"input":"sample"}"#.to_vec();
    body.resize(16 * 1024 * 1024 + 1, b' ');
    let (status, _) = post(app, body).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(secrets.reads.load(Ordering::SeqCst), 0);
    assert!(host.calls().is_empty());
}

#[tokio::test]
async fn embed_ignores_reserved_project_and_provider_hints() {
    let case: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_embeddings_reserved_fields.json"
    ))
    .unwrap();
    let keyless = (
        json!({"ai.embeddings.api_base": BASE, "ai.embeddings.model": MODEL, "ai.embeddings.dim": 2}),
        json!({}),
    );
    let (app, host) = router(
        keyless,
        Secrets::new(KEY),
        vec![rows(json!([
            {"object": "embedding", "index": 1, "embedding": [0.75, 1.0]},
            {"object": "embedding", "index": 0, "embedding": [0.25, 0.5]},
        ]))],
    );
    let (status, text) = post(app, case["request"]["body"].to_string()).await;
    assert_eq!(
        u64::from(status.as_u16()),
        case["response"]["status"].as_u64().unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        case["response"]["body"]
    );
    let calls = host.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
        case["side_effects"][0]["recorded"][0]["body"]
    );
}
