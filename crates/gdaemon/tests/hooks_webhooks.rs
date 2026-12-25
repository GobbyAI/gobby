//! Webhook management routes through the native front door.
//!
//! The expected values come from Python: the list and test routes in
//! `src/gobby/servers/routes/mcp/webhooks.py`, the endpoint defaults in
//! `src/gobby/config/extensions.py`, and the browser refusal in
//! `src/gobby/servers/auth_service.py` and `src/gobby/servers/middleware/auth.py`.
//! Both management claims stay Proxy in the compiled default until the family's activation.
//! They form their own route family, `webhooks`, because the hooks family goes Native at a
//! different cut. These tests route `webhooks` Native over a temporary home, so they hold the
//! dormant native handlers to Python's answers. The list differs by the operator's decision:
//! it shows only each URL's scheme, host and port, to every caller. The test route makes one
//! attempt, follows no redirect and verifies the endpoint's certificate, as Python's default
//! `httpx.AsyncClient` does. Unlike that client it ignores the environment's proxy, because
//! by the operator's decision it sends through webhook delivery's transport. Its fixed public
//! failure bodies are Python's. The exception text that Python logs is dropped, so a
//! sentinel carried in that text appears in no log record and no file under the home. The
//! shared front door refuses a confined browser's POST before any read or write.
//!
//! The proxy and log-capture tests change process-wide state, so they are plain tests that
//! set it before their runtime starts. nextest runs each test in its own process.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, Response};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::selectable;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::tls;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const LIST_PATH: &str = "/api/webhooks";
const TEST_PATH: &str = "/api/webhooks/test";
const PEER: &str = "127.0.0.1:4100";
const HOST: &str = "127.0.0.1:60887";
/// Nothing listens here: a request the front door proxies gets its typed 503.
const BACKEND: &str = "127.0.0.1:9";
const HUB_MACHINE_ID: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
/// The browser registry's clock, inside the claims' lifetime below.
const NOW: f64 = 1_700_000_000.0;

const OK_REPLY: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{}";
const REDIRECT_REPLY: &str =
    "HTTP/1.1 302 Found\r\nlocation: /elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
const UNAVAILABLE_REPLY: &str =
    "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// Carries a synthetic secret in each URL part that can hold one: user info, path, query and
/// fragment.
const SECRET_URL: &str = "https://synthetic-user:synthetic-password@hooks.example.test:8443\
    /synthetic-path?token=synthetic-token#synthetic-fragment";

/// Resolves one synthetic key to a local identity.
struct LocalKey {
    known_hash: String,
}

impl KeyResolver for LocalKey {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        let identity = (key_hash == self.known_hash).then(|| KeyIdentity {
            user_id: "synthetic-user".into(),
            machine_id: HUB_MACHINE_ID.into(),
            key_id: "synthetic-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

fn key() -> String {
    api_key_format::encode(&[9; 32])
}

/// Every browser capability is live.
struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

fn browser_claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: "synthetic-session".into(),
        project_id: "synthetic-project".into(),
        machine_id: HUB_MACHINE_ID.into(),
        agent_run_id: Some("synthetic-run".into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

/// The family context over `home`, with `values` as the active configuration.
fn context(home: &Path, values: Value) -> FamilyContext {
    let Value::Object(values) = values else {
        panic!("the configuration values are an object");
    };
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    })
}

/// The front door with the webhooks family routed Native over `home`. With a registry, the
/// front door owns the browser cookie (the native owner).
fn door(home: &Path, values: Value, browser: Option<&Arc<BrowserTestingRegistry>>) -> FrontDoor {
    let resolver: Arc<dyn KeyResolver> = Arc::new(LocalKey {
        known_hash: api_key_format::hash(&key()),
    });
    let auth = Arc::new(
        AuthState::new(
            "synthetic-secret".into(),
            Some(resolver),
            home.join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let backend: SocketAddr = BACKEND.parse().expect("the backend address");
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
    if let Some(registry) = browser {
        let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Live);
        state =
            state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(registry), liveness);
    }
    state.context = Arc::new(context(home, values));
    let families = selectable(None, home);
    let routes = BTreeMap::from([("webhooks".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

fn webhooks(enabled: bool, endpoints: Value) -> Value {
    json!({
        "hook_extensions.webhooks.enabled": enabled,
        "hook_extensions.webhooks.endpoints": endpoints,
    })
}

/// A request with the synthetic key, or with a browser cookie instead.
fn request(method: Method, path: &str, body: Option<Value>, cookie: Option<&str>) -> Request<Body> {
    let bytes = body.map_or_else(Vec::new, |body| {
        serde_json::to_vec(&body).expect("request bytes")
    });
    let has_body = !bytes.is_empty();
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(bytes))
        .expect("a request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    if has_body {
        headers.insert("content-type", HeaderValue::from_static("application/json"));
    }
    match cookie {
        Some(token) => {
            headers.insert(
                "cookie",
                HeaderValue::from_str(&format!("gobby_session={token}")).expect("a cookie"),
            );
        }
        None => {
            headers.insert(
                "authorization",
                HeaderValue::from_str(&format!("Bearer {}", key())).expect("a bearer header"),
            );
        }
    }
    request
}

fn peer() -> SocketAddr {
    PEER.parse().expect("the peer address")
}

async fn observe(response: Response<Body>) -> Value {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    json!({"status": status, "body": body})
}

/// Splits Python's `response_time_ms`, which varies by run, from an observed test answer.
fn timed(mut observed: Value) -> (Value, Option<Value>) {
    let elapsed = observed["body"]
        .as_object_mut()
        .and_then(|body| body.remove("response_time_ms"));
    (observed, elapsed)
}

/// Collects every row's outcome so one run reports each mismatch against its own row.
#[derive(Default)]
struct Rows {
    mismatches: Vec<String>,
}

impl Rows {
    fn check(&mut self, name: &str, want: Value, got: Value) {
        if want != got {
            self.mismatches
                .push(format!("{name}: expected {want} observed {got}"));
        }
    }

    fn finish(self) {
        assert!(
            self.mismatches.is_empty(),
            "webhook rows differ:\n{}",
            self.mismatches.join("\n")
        );
    }
}

/// One HTTP request a loopback listener read.
#[derive(Clone, Debug)]
struct Exchange {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Exchange {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A loopback HTTP listener that counts connections and answers each request once.
struct Listener {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
}

impl Listener {
    /// Binds before any runtime exists, so a test can publish the address first.
    fn bind() -> std::net::TcpListener {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking listener");
        listener
    }

    fn serve(listener: std::net::TcpListener, answer: fn(&Exchange) -> &'static str) -> Self {
        let listener = TcpListener::from_std(listener).expect("a runtime listener");
        let addr = listener.local_addr().expect("the listener address");
        let connections = Arc::new(AtomicUsize::new(0));
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let (counted, logged) = (Arc::clone(&connections), Arc::clone(&exchanges));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let logged = Arc::clone(&logged);
                tokio::spawn(async move {
                    if let Some(exchange) = read_exchange(&mut stream).await {
                        let reply = answer(&exchange);
                        logged.lock().expect("the exchange log").push(exchange);
                        let _ = stream.write_all(reply.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        });
        Self {
            addr,
            connections,
            exchanges,
        }
    }

    fn exchanges(&self) -> Vec<Exchange> {
        self.exchanges.lock().expect("the exchange log").clone()
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

async fn read_exchange(stream: &mut TcpStream) -> Option<Exchange> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Exchange {
        request_line,
        headers,
        body,
    })
}

fn current_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

fn temporary_home() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary home")
}

/// `list_webhooks` (webhooks.py:31-69) over a fully set endpoint and one that takes every
/// default (`WebhookEndpointConfig`, extensions.py:48-99). Headers are never listed. Python
/// lists the whole URL; here the user info, path, query and fragment stay out because each can
/// carry a secret, and a value with no scheme and host lists as null. The configuration is
/// global, so a confined browser session reads the same list (`browser_route_allowed` admits
/// GET, browser_sessions.py:81-87).
#[tokio::test]
async fn global_list_shows_only_url_scheme_host_and_port() {
    let home = temporary_home();
    let config = webhooks(
        false,
        json!([
            {
                "name": "synthetic-webhook-full",
                "url": SECRET_URL,
                "events": ["pre-tool-use", "stop"],
                "headers": {"X-Synthetic-Header": "synthetic-header-value"},
                "timeout": 2.5,
                "retry_count": 0,
                "retry_delay": 0.5,
                "can_block": true,
                "fail_closed": true,
                "enabled": false,
            },
            {"name": "synthetic-webhook-minimal", "url": "http://127.0.0.1:9/minimal"},
            {"name": "synthetic-webhook-placeholder", "url": "${SYNTHETIC_WEBHOOK_URL}"},
        ]),
    );
    let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
    let token = registry.mint("synthetic-user", &browser_claims());
    let door = door(home.path(), config, Some(&registry));
    let listed = json!({"status": 200, "body": {
        "success": true,
        "enabled": false,
        "endpoints": [
            {
                "name": "synthetic-webhook-full",
                "url": "https://hooks.example.test:8443",
                "events": ["pre-tool-use", "stop"],
                "enabled": false,
                "can_block": true,
                "fail_closed": true,
                "timeout": 2.5,
                "retry_count": 0,
            },
            {
                "name": "synthetic-webhook-minimal",
                "url": "http://127.0.0.1:9",
                "events": [],
                "enabled": true,
                "can_block": false,
                "fail_closed": false,
                "timeout": 10.0,
                "retry_count": 3,
            },
            {
                "name": "synthetic-webhook-placeholder",
                "url": null,
                "events": [],
                "enabled": true,
                "can_block": false,
                "fail_closed": false,
                "timeout": 10.0,
                "retry_count": 3,
            },
        ],
    }});
    let mut rows = Rows::default();
    for (caller, cookie) in [
        ("key caller", None),
        ("confined browser caller", Some(token.as_str())),
    ] {
        let response = door
            .handle(request(Method::GET, LIST_PATH, None, cookie), peer(), false)
            .await;
        rows.check(caller, listed.clone(), observe(response).await);
    }
    rows.finish();
}

const REDIRECT_NAME: &str = "synthetic-webhook-redirect";
const UNAVAILABLE_NAME: &str = "synthetic-webhook-unavailable";

fn endpoint_answer(exchange: &Exchange) -> &'static str {
    if exchange.request_line.contains("/redirect") {
        REDIRECT_REPLY
    } else {
        UNAVAILABLE_REPLY
    }
}

/// The test route sends through webhook delivery's transport: one attempt, no redirect, a
/// private address allowed, and no environment proxy. Python's route (webhooks.py:71-165)
/// uses the environment's proxy. A 302 pointing back at the endpoint and a retryable 503
/// each reach the endpoint once and come back as Python's failure body, and the proxy named
/// by the environment takes no connection.
#[test]
fn test_route_uses_delivery_transport_single_attempt_and_no_redirect() {
    let proxy = Listener::bind();
    let proxy_url = format!("http://{}", proxy.local_addr().expect("the proxy address"));
    // SAFETY: nextest runs this test alone in its own process, and no other thread exists
    // yet: the runtime starts below.
    unsafe {
        for name in ["HTTP_PROXY", "http_proxy"] {
            std::env::set_var(name, &proxy_url);
        }
        for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] {
            std::env::remove_var(name);
        }
    }
    current_thread().block_on(async move {
        let proxy = Listener::serve(proxy, |_| OK_REPLY);
        let target = Listener::serve(Listener::bind(), endpoint_answer);
        let home = temporary_home();
        let config = webhooks(
            true,
            json!([
                {
                    "name": REDIRECT_NAME,
                    "url": format!("http://{}/redirect", target.addr),
                    "headers": {"X-Synthetic-Webhook": "endpoint-header"},
                    "timeout": 5.0,
                },
                {
                    "name": UNAVAILABLE_NAME,
                    "url": format!("http://{}/unavailable", target.addr),
                    "timeout": 5.0,
                },
            ]),
        );
        let door = door(home.path(), config, None);
        let mut rows = Rows::default();
        for (name, status) in [(REDIRECT_NAME, 302), (UNAVAILABLE_NAME, 503)] {
            let body = json!({"name": name, "event_type": "synthetic_event"});
            let response = door
                .handle(request(Method::POST, TEST_PATH, Some(body), None), peer(), false)
                .await;
            let (observed, elapsed) = timed(observe(response).await);
            rows.check(
                name,
                json!({"status": 200, "body": {
                    "success": false,
                    "status_code": status,
                    "error": format!("HTTP {status}"),
                }}),
                observed,
            );
            rows.check(
                &format!("{name} response_time_ms is a non-negative number"),
                json!(true),
                json!(
                    elapsed
                        .as_ref()
                        .and_then(Value::as_f64)
                        .is_some_and(|ms| ms >= 0.0)
                ),
            );
        }
        let exchanges = target.exchanges();
        rows.check(
            "endpoint requests, one per test and no redirect",
            json!([
                "POST /redirect HTTP/1.1",
                "POST /unavailable HTTP/1.1",
            ]),
            json!(
                exchanges
                    .iter()
                    .map(|exchange| exchange.request_line.clone())
                    .collect::<Vec<_>>()
            ),
        );
        rows.check("endpoint connections", json!(2), json!(target.connections()));
        rows.check("proxy connections", json!(0), json!(proxy.connections()));
        if let Some(first) = exchanges.first() {
            let mut payload: Value = serde_json::from_slice(&first.body).unwrap_or(Value::Null);
            let timestamp = payload
                .as_object_mut()
                .and_then(|payload| payload.remove("timestamp"));
            rows.check(
                "test payload",
                json!({
                    "event_type": "synthetic_event",
                    "test": true,
                    "data": {
                        "message": format!("Test event from gobby CLI for webhook '{REDIRECT_NAME}'"),
                    },
                }),
                payload,
            );
            rows.check(
                "test payload timestamp is a number",
                json!(true),
                json!(timestamp.as_ref().is_some_and(Value::is_number)),
            );
            rows.check(
                "configured endpoint header",
                json!("endpoint-header"),
                json!(first.header("x-synthetic-webhook")),
            );
        }
        rows.finish();
    });
}

/// A confined browser session's POST to the test route is refused with a 403 before any
/// read or write (auth_service.py:302-320, middleware/auth.py:197-208): the endpoint's
/// listener takes no connection. This guards the shared front door's `route_allowed`; the
/// webhooks family adds no refusal of its own.
#[tokio::test]
async fn confined_webhook_test_door_refuses_before_effects() {
    let home = temporary_home();
    let target = Listener::serve(Listener::bind(), |_| OK_REPLY);
    let url = format!("http://{}/confined", target.addr);
    let config = webhooks(
        true,
        json!([{"name": "synthetic-webhook-confined", "url": url}]),
    );
    let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
    let token = registry.mint("synthetic-user", &browser_claims());
    let door = door(home.path(), config, Some(&registry));
    let mut rows = Rows::default();
    let tested = door
        .handle(
            request(
                Method::POST,
                TEST_PATH,
                Some(json!({"name": "synthetic-webhook-confined"})),
                Some(token.as_str()),
            ),
            peer(),
            false,
        )
        .await;
    rows.check(
        "confined POST to the test route",
        json!({"status": 403, "body": {
            "error": "Request rejected",
            "code": "browser_authority_refused",
        }}),
        observe(tested).await,
    );
    rows.check(
        "endpoint connections after the refused POST",
        json!(0),
        json!(target.connections()),
    );
    rows.finish();
}

/// Every log line the process writes at DEBUG or above.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("the captured logs")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("the captured logs")).into_owned()
    }
}

/// Files under `root` whose bytes contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read(&path).is_ok_and(|bytes| {
                bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            }) {
                found.push(path.display().to_string());
            }
        }
    }
    found
}

const CAPTURE_CONTROL: &str = "synthetic-capture-control-line";

/// Runs the test route for `name` with log capture installed process-wide, and checks
/// Python's public failure body and that `sentinel` reaches no log line and no home file.
fn sentinel_case(
    name: &str,
    endpoint: impl FnOnce(SocketAddr) -> Value,
    sentinel: &str,
    public_error: &str,
) {
    let logs = Captured::default();
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .try_init()
        .expect("the process-wide log capture");
    current_thread().block_on(async move {
        let target = Listener::serve(Listener::bind(), |_| OK_REPLY);
        let home = temporary_home();
        let door = door(
            home.path(),
            webhooks(true, json!([endpoint(target.addr)])),
            None,
        );
        let response = door
            .handle(
                request(Method::POST, TEST_PATH, Some(json!({"name": name})), None),
                peer(),
                false,
            )
            .await;
        tracing::warn!("{CAPTURE_CONTROL}");
        let mut rows = Rows::default();
        rows.check(
            "public failure body",
            json!({"status": 200, "body": {"success": false, "error": public_error}}),
            observe(response).await,
        );
        let text = logs.text();
        rows.check(
            "log capture control",
            json!(true),
            json!(text.contains(CAPTURE_CONTROL)),
        );
        rows.check(
            "log lines carrying the sentinel",
            json!([]),
            json!(
                text.lines()
                    .filter(|line| line.contains(sentinel))
                    .collect::<Vec<_>>()
            ),
        );
        rows.check(
            "home files carrying the sentinel",
            json!([]),
            json!(files_containing(home.path(), sentinel)),
        );
        rows.finish();
    });
}

/// A `RequestError` (webhooks.py:153-160). The header value breaks HTTP framing, so httpx
/// raises `LocalProtocolError` after connecting, and h11's message quotes the value
/// (`h11/_headers.py:166`). Python answers "Request failed" and logs the exception.
#[test]
fn test_route_diagnostics_omit_request_exception_sentinel() {
    let sentinel = "webhook-request-sentinel-4b1d";
    sentinel_case(
        "synthetic-webhook-request-error",
        |addr| {
            json!({
                "name": "synthetic-webhook-request-error",
                "url": format!("http://{addr}/sentinel"),
                "headers": {"X-Synthetic-Sentinel": format!("{sentinel}\r\nX-Injected: synthetic")},
            })
        },
        sentinel,
        "Request failed",
    );
}

/// An unexpected exception (webhooks.py:163-165). The host is shaped like an IPv4 address
/// but has octets out of range. It passes Python's endpoint validation
/// (`config/url_validation.py:10-34`), but httpx refuses it before any connection with
/// `InvalidURL`, which is not a `RequestError`, and its message quotes the host
/// (`httpx/_urlparse.py:154,352-361`). Python answers "Webhook test failed" and logs the
/// exception. The sentinel is the host itself, so neither the exception text nor the URL
/// may reach a log line.
#[test]
fn test_route_diagnostics_omit_unexpected_exception_sentinel() {
    let sentinel = "999.431.867.255";
    sentinel_case(
        "synthetic-webhook-unexpected-error",
        |_| {
            json!({
                "name": "synthetic-webhook-unexpected-error",
                "url": format!("http://{sentinel}/hook"),
            })
        },
        sentinel,
        "Webhook test failed",
    );
}

/// httpx verifies the endpoint's certificate by default. A loopback endpoint presenting a
/// self-signed certificate the client does not trust fails the handshake, which httpx raises
/// as `ConnectError`, a `RequestError` (webhooks.py:153-160). Python answers "Request failed",
/// and no request reaches the endpoint's handler.
#[tokio::test]
async fn test_route_rejects_untrusted_loopback_certificate() {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .expect("a self-signed certificate");
    let config = tls::server_config(
        certified.cert.pem().as_bytes(),
        certified.key_pair.serialize_pem().as_bytes(),
    )
    .expect("a TLS server configuration");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback listener");
    let addr = listener.local_addr().expect("the listener address");
    let handshakes = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (shook, served) = (Arc::clone(&handshakes), Arc::clone(&requests));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let (shook, served) = (Arc::clone(&shook), Arc::clone(&served));
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                shook.fetch_add(1, Ordering::SeqCst);
                let mut chunk = [0_u8; 4096];
                if matches!(stream.read(&mut chunk).await, Ok(read) if read > 0) {
                    served.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(OK_REPLY.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    let home = temporary_home();
    let name = "synthetic-webhook-untrusted-tls";
    let config = webhooks(
        true,
        json!([{"name": name, "url": format!("https://127.0.0.1:{}/tls", addr.port())}]),
    );
    let door = door(home.path(), config, None);
    let response = door
        .handle(
            request(Method::POST, TEST_PATH, Some(json!({"name": name})), None),
            peer(),
            false,
        )
        .await;
    let mut rows = Rows::default();
    rows.check(
        "untrusted certificate",
        json!({"status": 200, "body": {"success": false, "error": "Request failed"}}),
        observe(response).await,
    );
    rows.check(
        "completed handshakes",
        json!(0),
        json!(handshakes.load(Ordering::SeqCst)),
    );
    rows.check(
        "requests reaching the endpoint handler",
        json!(0),
        json!(requests.load(Ordering::SeqCst)),
    );
    rows.finish();
}

/// A loopback listener that accepts and reads but never answers, holding every connection.
fn silent(listener: std::net::TcpListener) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::from_std(listener).expect("a runtime listener");
    let addr = listener.local_addr().expect("the listener address");
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (addr, connections)
}

/// The test route's fixed answers (webhooks.py:87-119) and its timeout (:151-152). A body
/// that is not JSON and a missing name are 400s with FastAPI's `detail` body. Disabled
/// webhooks, an unknown name and a disabled endpoint answer before any request. An endpoint
/// that never answers times out after its own timeout (1 s, the minimum, extensions.py:66-71)
/// with one connection.
#[tokio::test]
async fn test_route_fixed_failure_bodies_match_python() {
    let home = temporary_home();
    let (silent_addr, silent_connections) = silent(Listener::bind());
    let endpoints = json!([
        {
            "name": "synthetic-webhook-silent",
            "url": format!("http://{silent_addr}/silent"),
            "timeout": 1.0,
        },
        {
            "name": "synthetic-webhook-off",
            "url": "http://127.0.0.1:9/off",
            "enabled": false,
        },
    ]);
    let enabled = door(home.path(), webhooks(true, endpoints.clone()), None);
    let disabled = door(home.path(), webhooks(false, endpoints), None);
    let failure = |error: &str| json!({"status": 200, "body": {"success": false, "error": error}});
    let mut rows = Rows::default();

    let mut not_json = request(Method::POST, TEST_PATH, None, None);
    *not_json.body_mut() = Body::from("not json");
    not_json
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    rows.check(
        "body that is not JSON",
        json!({"status": 400, "body": {"detail": "Invalid JSON body"}}),
        observe(enabled.handle(not_json, peer(), false).await).await,
    );
    for (row, door, body, want) in [
        (
            "missing name",
            &enabled,
            json!({}),
            json!({"status": 400, "body": {"detail": "Webhook name required"}}),
        ),
        (
            "webhooks disabled",
            &disabled,
            json!({"name": "synthetic-webhook-silent"}),
            failure("Webhooks are disabled"),
        ),
        (
            "unknown name",
            &enabled,
            json!({"name": "synthetic-webhook-missing"}),
            failure("Webhook not found: synthetic-webhook-missing"),
        ),
        (
            "endpoint disabled",
            &enabled,
            json!({"name": "synthetic-webhook-off"}),
            failure("Webhook is disabled: synthetic-webhook-off"),
        ),
    ] {
        let response = door
            .handle(
                request(Method::POST, TEST_PATH, Some(body), None),
                peer(),
                false,
            )
            .await;
        rows.check(row, want, observe(response).await);
    }
    rows.check(
        "connections before the timeout row",
        json!(0),
        json!(silent_connections.load(Ordering::SeqCst)),
    );
    let response = enabled
        .handle(
            request(
                Method::POST,
                TEST_PATH,
                Some(json!({"name": "synthetic-webhook-silent"})),
                None,
            ),
            peer(),
            false,
        )
        .await;
    rows.check(
        "endpoint that never answers",
        failure("Request timed out"),
        observe(response).await,
    );
    rows.check(
        "connections to the silent endpoint",
        json!(1),
        json!(silent_connections.load(Ordering::SeqCst)),
    );
    rows.finish();
}
