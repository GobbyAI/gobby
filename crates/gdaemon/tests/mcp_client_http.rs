//! The external MCP pool's HTTP transports: streamable HTTP and legacy SSE.
//!
//! Each test drives the pool against [`Upstream`], an in-process server that speaks both
//! protocols by hand, so the client is checked against the wire and not against its own library.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use futures_util::stream;
use gobby_daemon::front_door::tls;
use gobby_daemon::mcp_client::{
    McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use serde_json::{Map, Value, json};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");
const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const CHALLENGE: &str = "Bearer resource_metadata=\"https://auth.example/metadata\"";
const SESSION: &str = "session-1";
/// The message endpoint the legacy stream advertises.
const ENDPOINT: &str = "/messages?session=1";
/// Where the server also serves every path, without a redirect.
const MOVED: &str = "/moved";
const BOTH: [Transport; 2] = [Transport::Http, Transport::Sse];
/// The protocol without a handshake, and the newest one that `initialize` opens.
const MODERN: &str = "2026-07-28";
const HANDSHAKE_ERA: &str = "2025-11-25";
/// The `_meta` keys that a modern request carries.
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_KEY: &str = "io.modelcontextprotocol/clientInfo";

/// What the server has seen and how it answers.
#[derive(Default)]
struct Seen {
    /// The only bearer it accepts.
    bearer: String,
    /// Redirects every request to this base, except one already under [`MOVED`].
    redirect: Option<String>,
    /// The legacy `endpoint` event's data; [`ENDPOINT`] when unset.
    endpoint: Option<String>,
    /// Every request, as `METHOD target`, the target's query included.
    requests: Vec<String>,
    /// Requests refused for their bearer.
    rejected: usize,
    /// Requests that lacked the spec's other header.
    unmarked: usize,
    /// The open legacy stream.
    events: Option<mpsc::UnboundedSender<String>>,
    /// Spoils the next tool call's answer.
    fault: Option<Fault>,
    /// Every JSON-RPC message that passed the bearer check.
    messages: Vec<Value>,
    /// The status, content type and body that answer `server/discover`. An empty 400 when unset,
    /// as from a server that demands a session first.
    discovery: Option<(StatusCode, &'static str, Value)>,
}

impl Seen {
    fn methods(&self) -> Vec<&str> {
        let messages = self.messages.iter();
        messages
            .filter_map(|message| message["method"].as_str())
            .collect()
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// A 404, which says that the session is gone. Its JSON-RPC error names no request, as from
    /// Python's MCP server.
    Expired,
    /// A 404 whose JSON-RPC error names the call, so it answers it.
    Unknown,
    /// The event stream ends without the answer.
    Cut,
    /// A 400 whose JSON-RPC error names no request.
    Nameless,
    /// The right answer as JSON, padded past the size limit.
    Oversized,
}

struct Upstream {
    base: String,
    seen: Mutex<Seen>,
}

impl Upstream {
    async fn start(bearer: &str) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let address = listener.local_addr().expect("a bound address");
        let upstream = Arc::new(Self {
            base: format!("http://{address}"),
            seen: Mutex::new(Seen {
                bearer: bearer.to_owned(),
                ..Seen::default()
            }),
        });
        let router = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&upstream));
        tokio::spawn(async move { axum::serve(listener, router).await });
        upstream
    }

    fn with<T>(&self, read: impl FnOnce(&mut Seen) -> T) -> T {
        read(&mut self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn spec(&self, transport: Transport, bearer: &str) -> ServerSpec {
        let path = match transport {
            Transport::Sse => "sse",
            _ => "mcp",
        };
        remote(transport, &format!("{}/{path}", self.base), bearer)
    }
}

fn response(status: StatusCode, kind: &str, body: impl Into<Body>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, kind)
        .body(body.into())
        .expect("a response")
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

async fn handle(State(upstream): State<Arc<Upstream>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 1 << 20).await.expect("a small body");
    let asked = parts.uri.to_string();
    let moved = parts.uri.path().strip_prefix(MOVED);
    let path = moved.unwrap_or(parts.uri.path());
    let named = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let refused = upstream.with(|seen| {
        seen.requests.push(format!("{} {asked}", parts.method));
        if named("x-spec-header").as_deref() != Some("from the spec") {
            seen.unmarked += 1;
        }
        if named("authorization") != Some(format!("Bearer {}", seen.bearer)) {
            seen.rejected += 1;
            let mut refusal = empty(StatusCode::UNAUTHORIZED);
            let challenge = CHALLENGE.parse().expect("a header value");
            refusal
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, challenge);
            return Some(refusal);
        }
        let target = seen.redirect.as_ref().filter(|_| moved.is_none());
        target.map(|target| {
            let mut redirect = empty(StatusCode::TEMPORARY_REDIRECT);
            let location = format!("{target}{asked}").parse().expect("a header value");
            redirect.headers_mut().insert(header::LOCATION, location);
            redirect
        })
    });
    if let Some(refused) = refused {
        return refused;
    }
    let message: Value = serde_json::from_slice(&body).unwrap_or_default();
    let fault = upstream.with(|seen| seen.fault.take_if(|_| message["method"] == "tools/call"));
    let refusal = |status: StatusCode, id: &Value| {
        let error = json!({"code": -32600, "message": "refused"});
        let refusal = json!({"jsonrpc": "2.0", "id": id, "error": error}).to_string();
        response(status, "application/json", refusal)
    };
    match fault {
        Some(Fault::Expired) => return refusal(StatusCode::NOT_FOUND, &Value::Null),
        Some(Fault::Unknown) => return refusal(StatusCode::NOT_FOUND, &message["id"]),
        Some(Fault::Cut) if path == "/mcp" => {
            return response(StatusCode::OK, "text/event-stream", Body::empty());
        }
        Some(Fault::Cut) => {
            upstream.with(|seen| seen.events = None);
            return empty(StatusCode::ACCEPTED);
        }
        Some(Fault::Nameless) => return refusal(StatusCode::BAD_REQUEST, &Value::Null),
        Some(Fault::Oversized) => {
            let answer = answer(&body).expect("a call has an answer").to_string();
            let padded = format!("{answer}{}", " ".repeat(16 << 20));
            return response(StatusCode::OK, "application/json", padded);
        }
        None => {}
    }
    if parts.method == Method::POST {
        upstream.with(|seen| seen.messages.push(message.clone()));
    }
    if message["method"] == "server/discover" {
        return discovery(upstream.with(|seen| seen.discovery.clone()), &message["id"]);
    }
    match (&parts.method, path) {
        (&Method::POST, "/mcp") => streamable(&body, named("mcp-session-id").as_deref()),
        (&Method::DELETE, "/mcp") => empty(StatusCode::OK),
        (&Method::GET, "/sse") => upstream.with(open_stream),
        (&Method::POST, "/messages") => {
            if let Some(answer) = answer(&body) {
                let event = format!("event: message\ndata: {answer}\n\n");
                upstream.with(|seen| seen.events.as_ref().map(|events| events.send(event)));
            }
            empty(StatusCode::ACCEPTED)
        }
        // Streamable HTTP without the optional server-to-client stream.
        (&Method::GET, "/mcp") => empty(StatusCode::METHOD_NOT_ALLOWED),
        _ => empty(StatusCode::NOT_FOUND),
    }
}

/// Answers `server/discover`, giving a JSON-RPC body the request's id. The answer names a session,
/// which only an `initialize` answer may open. A redirect leads to another origin.
fn discovery(planned: Option<(StatusCode, &'static str, Value)>, id: &Value) -> Response {
    let Some((status, kind, mut body)) = planned else {
        return empty(StatusCode::BAD_REQUEST);
    };
    let body = match body.as_str() {
        Some(text) => text.to_owned(),
        None => {
            body["jsonrpc"] = json!("2.0");
            body["id"] = id.clone();
            body.to_string()
        }
    };
    let body = match kind {
        "text/event-stream" => format!("event: message\ndata: {body}\n\n"),
        _ => body,
    };
    let mut reply = response(status, kind, body);
    let session = "probe-session".parse().expect("a header value");
    reply.headers_mut().insert("mcp-session-id", session);
    if status.is_redirection() {
        let elsewhere = "http://127.0.0.1:9/mcp".parse().expect("a header value");
        reply.headers_mut().insert(header::LOCATION, elsewhere);
    }
    reply
}

/// One streamable HTTP exchange. A tool call is answered as an event stream and everything else
/// as JSON, because a client must take both. A request that names the modern protocol needs no
/// session.
fn streamable(body: &[u8], session: Option<&str>) -> Response {
    let message = serde_json::from_slice::<Value>(body).expect("a JSON-RPC message");
    let method = message["method"].as_str().map(str::to_owned);
    let modern = message["params"]["_meta"][VERSION_KEY] == MODERN;
    let opening = method.as_deref() == Some("initialize");
    if !opening && !modern && session != Some(SESSION) {
        return empty(StatusCode::BAD_REQUEST);
    }
    let Some(answer) = answer(body) else {
        return empty(StatusCode::ACCEPTED);
    };
    if method.as_deref() == Some("tools/call") {
        let event = format!("event: message\ndata: {answer}\n\n");
        return response(StatusCode::OK, "text/event-stream", event);
    }
    let mut reply = response(StatusCode::OK, "application/json", answer.to_string());
    if opening {
        let session = SESSION.parse().expect("a header value");
        reply.headers_mut().insert("mcp-session-id", session);
    }
    reply
}

/// Opens the legacy stream, which names the message endpoint first.
fn open_stream(seen: &mut Seen) -> Response {
    let (events, receiver) = mpsc::unbounded_channel();
    let endpoint = seen.endpoint.as_deref().unwrap_or(ENDPOINT);
    events
        .send(format!("event: endpoint\ndata: {endpoint}\n\n"))
        .expect("the stream is open");
    seen.events = Some(events);
    let stream = stream::unfold(receiver, |mut receiver| async move {
        let event = receiver.recv().await?;
        Some((Ok::<_, Infallible>(Bytes::from(event)), receiver))
    });
    response(
        StatusCode::OK,
        "text/event-stream",
        Body::from_stream(stream),
    )
}

/// The JSON-RPC answer, or none for a notification.
fn answer(body: &[u8]) -> Option<Value> {
    let message: Value = serde_json::from_slice(body).expect("a JSON-RPC message");
    let id = message.get("id")?;
    let params = &message["params"];
    let text = |text: &str| json!({"content": [{"type": "text", "text": text}]});
    let tool = |name: &str| json!({"name": name, "inputSchema": {"type": "object"}});
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "http-fixture", "version": "1"},
        }),
        "tools/list" => json!({"tools": [tool("echo"), tool("whoami")]}),
        "tools/call" if params["name"] == "echo" => {
            text(params["arguments"]["text"].as_str().unwrap_or_default())
        }
        "tools/call" => text("http-fixture"),
        _ => {
            let error = json!({"code": -32601, "message": "method not found"});
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn remote(transport: Transport, url: &str, bearer: &str) -> ServerSpec {
    ServerSpec {
        id: format!("{transport:?}"),
        transport,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        runtime_hook: None,
        runtime_launch: None,
        url: Some(url.to_owned()),
        headers: BTreeMap::from([
            ("Authorization".to_owned(), format!("Bearer {bearer}")),
            ("X-Spec-Header".to_owned(), "from the spec".to_owned()),
        ]),
        connect_timeout_ms: 30_000,
    }
}

/// Short connect retries, the daemon binary as watchdog host and the server log in `dir`.
fn config(dir: &Path) -> PoolConfig {
    PoolConfig {
        connect_retry_delays: vec![Duration::from_millis(10); 3],
        watchdog_host: GDAEMON.into(),
        server_log: dir.join("mcp-servers.log"),
        ..PoolConfig::default()
    }
}

fn log_dir() -> tempfile::TempDir {
    let base = fs::canonicalize(std::env::temp_dir()).expect("resolve the system temporary root");
    tempfile::tempdir_in(base).expect("a log directory")
}

fn request(call_id: &str, op: McpOp, server: &ServerSpec) -> McpRequest {
    McpRequest {
        call_id: call_id.to_owned(),
        op,
        server: server.clone(),
        tool: None,
        arguments: None,
        uri: None,
        timeout_ms: 60_000,
    }
}

fn call(call_id: &str, server: &ServerSpec, tool: &str, arguments: Value) -> McpRequest {
    let arguments: Map<String, Value> = serde_json::from_value(arguments).expect("an object");
    McpRequest {
        tool: Some(tool.to_owned()),
        arguments: Some(arguments),
        ..request(call_id, McpOp::CallTool, server)
    }
}

/// The reply's first text block, or its error code.
fn text(reply: &McpReply) -> Result<&str, McpErrorCode> {
    match reply {
        McpReply::Ok { result, .. } => Ok(result["content"][0]["text"].as_str().unwrap_or("")),
        McpReply::Err(error) => Err(error.code),
    }
}

async fn echo(pool: &Pool, server: &ServerSpec, say: &str) -> McpReply {
    pool.request(call(say, server, "echo", json!({"text": say})))
        .await
}

/// Lists the tools and calls one twice on one connection.
async fn round_trip(pool: &Pool, server: &ServerSpec) {
    let listed = pool
        .request(request("list", McpOp::ListTools, server))
        .await;
    let names: Result<Vec<&str>, McpErrorCode> = match &listed {
        McpReply::Ok { result, .. } => Ok(result["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str())
            .collect()),
        McpReply::Err(error) => Err(error.code),
    };
    assert_eq!(names, Ok(vec!["echo", "whoami"]), "the listed tools");
    for say in ["one", "two"] {
        assert_eq!(text(&echo(pool, server, say).await), Ok(say));
    }
}

fn connected(pool: &Pool, server: &ServerSpec) -> bool {
    pool.status()
        .iter()
        .any(|status| status.server_id == server.id && status.connected)
}

// 1.3.1
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streamable_http_round_trip_sends_headers() {
    let dir = log_dir();
    let upstream = Upstream::start("good").await;
    let pool = Pool::new(config(dir.path()));

    round_trip(&pool, &upstream.spec(Transport::Http, "good")).await;
    pool.shutdown().await;

    upstream.with(|seen| {
        assert_eq!(
            (seen.rejected, seen.unmarked),
            (0, 0),
            "every request carries both of the spec's headers"
        );
        assert!(
            seen.requests
                .iter()
                .all(|request| request.ends_with(" /mcp")),
            "every request goes to the spec's URL"
        );
        let posts = seen.requests.iter().filter(|r| *r == "POST /mcp").count();
        assert_eq!(
            posts, 6,
            "one probe and one handshake of two messages serve three calls"
        );
    });
}

/// A server that answers `server/discover` with a modern version is served without `initialize`,
/// and every request names the protocol and Gobby.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_modern_server_is_served_without_initialize() {
    let dir = log_dir();
    let upstream = Upstream::start("good").await;
    let modern = json!({"result": {
        "resultType": "complete",
        "supportedVersions": [MODERN],
        "capabilities": {"tools": {}},
        "ttlMs": 0,
        "cacheScope": "private",
    }});
    upstream.with(|seen| seen.discovery = Some((StatusCode::OK, "application/json", modern)));
    let pool = Pool::new(config(dir.path()));

    round_trip(&pool, &upstream.spec(Transport::Http, "good")).await;
    pool.shutdown().await;

    upstream.with(|seen| {
        assert_eq!(
            seen.methods(),
            ["server/discover", "tools/list", "tools/call", "tools/call"]
        );
        for message in &seen.messages {
            let meta = &message["params"]["_meta"];
            assert_eq!(meta[VERSION_KEY], MODERN, "{}", message["method"]);
            assert_eq!(meta[CLIENT_KEY]["name"], "gobby", "{}", message["method"]);
        }
    });
}

/// Every answer to `server/discover` that does not show a modern server leads to `initialize`, as
/// in Python's MCP client, and a session the refusal names is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_does_not_know_discovery_is_initialized() {
    const JSON: &str = "application/json";
    const STREAM: &str = "text/event-stream";
    let error = |code: i32, data: Value| json!({"error": {"code": code, "message": "refused", "data": data}});
    let legacy = json!({"result": {
        "resultType": "complete",
        "supportedVersions": [HANDSHAKE_ERA],
        "capabilities": {"tools": {}},
        "ttlMs": 0,
        "cacheScope": "private",
    }});
    let versions = json!({"supported": [HANDSHAKE_ERA], "requested": MODERN});
    for (case, status, kind, body) in [
        ("unknown method", 200, JSON, error(-32601, Value::Null)),
        ("refused in the body", 400, JSON, error(-32600, Value::Null)),
        (
            "refused in a stream",
            200,
            STREAM,
            error(-32600, Value::Null),
        ),
        ("header mismatch", 400, JSON, error(-32020, Value::Null)),
        ("missing capability", 400, JSON, error(-32021, Value::Null)),
        ("older versions only", 400, JSON, error(-32022, versions)),
        ("unnamed versions", 400, JSON, error(-32022, Value::Null)),
        ("discovery of older versions", 200, JSON, legacy),
        ("unreadable result", 200, JSON, json!({"result": {}})),
        ("no JSON", 200, JSON, json!("nothing here")),
        ("a page", 200, "text/html", json!("<p>hello</p>")),
        ("redirected elsewhere", 307, "text/plain", json!("")),
        ("not found", 404, "text/html", json!("<p>missing</p>")),
        ("forbidden", 403, "text/plain", json!("")),
        ("server error", 500, "text/plain", json!("")),
    ] {
        let dir = log_dir();
        let upstream = Upstream::start("good").await;
        let status = StatusCode::from_u16(status).expect("a status");
        upstream.with(|seen| seen.discovery = Some((status, kind, body)));
        let pool = Pool::new(config(dir.path()));

        let reply = echo(&pool, &upstream.spec(Transport::Http, "good"), "said").await;
        pool.shutdown().await;

        assert_eq!(text(&reply), Ok("said"), "{case}");
        upstream.with(|seen| {
            assert_eq!(
                seen.methods(),
                [
                    "server/discover",
                    "initialize",
                    "notifications/initialized",
                    "tools/call"
                ],
                "{case}"
            );
            let offer = &seen.messages[1]["params"];
            assert_eq!(offer["protocolVersion"], HANDSHAKE_ERA, "{case}");
            assert_eq!(offer["clientInfo"]["name"], "gobby", "{case}");
        });
    }
}

/// A server that names only versions this client does not know is refused, without `initialize`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_a_common_version_is_refused() {
    let dir = log_dir();
    let upstream = Upstream::start("good").await;
    let data = json!({"supported": ["2099-01-01"], "requested": MODERN});
    let refusal = json!({"error": {"code": -32022, "message": "unsupported", "data": data}});
    upstream.with(|seen| {
        seen.discovery = Some((StatusCode::BAD_REQUEST, "application/json", refusal));
    });
    let pool = Pool::new(config(dir.path()));

    let reply = echo(&pool, &upstream.spec(Transport::Http, "good"), "said").await;
    pool.shutdown().await;

    assert!(matches!(reply, McpReply::Err(_)), "the connect fails");
    upstream.with(|seen| {
        let methods = seen.methods();
        assert!(!methods.is_empty(), "the server was asked");
        assert!(methods.iter().all(|method| *method == "server/discover"));
    });
}

// 1.3.2
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_sse_round_trip() {
    let dir = log_dir();
    let upstream = Upstream::start("good").await;
    let pool = Pool::new(config(dir.path()));

    round_trip(&pool, &upstream.spec(Transport::Sse, "good")).await;
    pool.shutdown().await;

    upstream.with(|seen| {
        assert_eq!(
            (seen.rejected, seen.unmarked),
            (0, 0),
            "every request carries both of the spec's headers"
        );
        let mut expected = vec!["GET /sse".to_owned()];
        expected.extend(vec![format!("POST {ENDPOINT}"); 5]);
        assert_eq!(
            seen.requests, expected,
            "one stream, then every message to the advertised endpoint"
        );
    });
}

// 1.3.3
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthorized_is_typed_and_new_bearer_reconnects() {
    let refusal = |reply: McpReply| match reply {
        McpReply::Ok { .. } => None,
        McpReply::Err(error) => Some((error.code, error.www_authenticate)),
    };
    let unauthorized = Some((McpErrorCode::Unauthorized, Some(CHALLENGE.to_owned())));
    for transport in BOTH {
        let dir = log_dir();
        let upstream = Upstream::start("first").await;
        let pool = Pool::new(config(dir.path()));
        let [stale, first, second] =
            ["stale", "first", "second"].map(|bearer| upstream.spec(transport, bearer));

        // At connect.
        assert_eq!(
            refusal(echo(&pool, &stale, "a").await),
            unauthorized,
            "{transport:?}: a refused connect"
        );
        assert_eq!(
            upstream.with(|seen| seen.rejected),
            1,
            "{transport:?}: a refused bearer is not retried"
        );
        assert!(!connected(&pool, &stale));
        assert_eq!(text(&echo(&pool, &first, "b").await), Ok("b"));

        // On an open connection.
        upstream.with(|seen| seen.bearer = "second".to_owned());
        assert_eq!(
            refusal(echo(&pool, &first, "c").await),
            unauthorized,
            "{transport:?}: a refused request"
        );
        assert!(
            !connected(&pool, &first),
            "{transport:?}: a 401 drops the connection"
        );
        assert_eq!(text(&echo(&pool, &second, "d").await), Ok("d"));
        pool.shutdown().await;
    }
}

/// How a server tries to send the spec's headers to another origin.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lure {
    RedirectedConnect,
    RedirectedCall,
    AdvertisedEndpoint,
    /// The endpoint is on the configured origin but brings its own credentials.
    AdvertisedCredentials,
}

/// A server cannot send the spec's headers to another origin, by a redirect or by the endpoint
/// it advertises. The other server would accept them, so following either would succeed. Nor can
/// the advertised endpoint bring credentials of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spec_headers_never_leave_the_configured_origin() {
    for (transport, lure) in [
        (Transport::Http, Lure::RedirectedConnect),
        (Transport::Http, Lure::RedirectedCall),
        (Transport::Sse, Lure::RedirectedConnect),
        (Transport::Sse, Lure::RedirectedCall),
        (Transport::Sse, Lure::AdvertisedEndpoint),
        (Transport::Sse, Lure::AdvertisedCredentials),
    ] {
        let dir = log_dir();
        let other = Upstream::start("good").await;
        let upstream = Upstream::start("good").await;
        let server = upstream.spec(transport, "good");
        let pool = Pool::new(config(dir.path()));

        if lure == Lure::RedirectedCall {
            let opened = echo(&pool, &server, "open").await;
            assert_eq!(text(&opened), Ok("open"), "{transport:?}, {lure:?}");
        }
        upstream.with(|seen| match lure {
            Lure::AdvertisedEndpoint => seen.endpoint = Some(format!("{}/messages", other.base)),
            Lure::AdvertisedCredentials => {
                let own = upstream.base.replace("://", "://user:word@");
                seen.endpoint = Some(format!("{own}/messages"));
            }
            _ => seen.redirect = Some(other.base.clone()),
        });
        let reply = echo(&pool, &server, "a").await;
        pool.shutdown().await;

        let code = text(&reply).err();
        if lure == Lure::RedirectedCall {
            assert!(code.is_some(), "{transport:?}, {lure:?}: the call fails");
        } else {
            let refused = Some(McpErrorCode::ConnectFailed);
            assert_eq!(code, refused, "{transport:?}, {lure:?}");
        }
        assert!(
            other.with(|seen| seen.requests.is_empty()),
            "{transport:?}, {lure:?}: the other origin is never contacted"
        );
    }
}

/// A redirect within the configured origin is followed, with the spec's headers, as Python does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redirect_within_the_origin_is_followed() {
    for transport in BOTH {
        let dir = log_dir();
        let upstream = Upstream::start("good").await;
        upstream.with(|seen| seen.redirect = Some(format!("{}{MOVED}", upstream.base)));
        let pool = Pool::new(config(dir.path()));

        round_trip(&pool, &upstream.spec(transport, "good")).await;
        pool.shutdown().await;

        upstream.with(|seen| {
            assert_eq!(
                (seen.rejected, seen.unmarked),
                (0, 0),
                "{transport:?}: every request carries both of the spec's headers"
            );
            let followed = match transport {
                Transport::Sse => format!("POST {MOVED}{ENDPOINT}"),
                _ => format!("POST {MOVED}/mcp"),
            };
            assert!(
                seen.requests.contains(&followed),
                "{transport:?}: a message's redirect is followed to its full target"
            );
        });
    }
}

/// A call that fails after it was sent is answered at once and never sent again, and the next
/// call succeeds, on a new connection when the old one is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_call_is_not_resent_and_the_next_one_succeeds() {
    const CLOSED: McpErrorCode = McpErrorCode::TransportClosed;
    const REFUSED: McpErrorCode = McpErrorCode::ServerError;
    const CALL: usize = 1;
    /// The `initialize` handshake, after a probe on streamable HTTP.
    const SSE: usize = 2;
    const HTTP: usize = 1 + SSE;
    for (transport, fault, code, next) in [
        (Transport::Http, Fault::Expired, CLOSED, HTTP + CALL),
        (Transport::Http, Fault::Unknown, REFUSED, CALL),
        (Transport::Http, Fault::Cut, CLOSED, CALL),
        (Transport::Http, Fault::Nameless, REFUSED, CALL),
        (Transport::Http, Fault::Oversized, CLOSED, HTTP + CALL),
        (Transport::Sse, Fault::Expired, CLOSED, SSE + CALL),
        (Transport::Sse, Fault::Cut, CLOSED, SSE + CALL),
    ] {
        let connect = match transport {
            Transport::Sse => SSE,
            _ => HTTP,
        };
        let dir = log_dir();
        let upstream = Upstream::start("good").await;
        upstream.with(|seen| seen.fault = Some(fault));
        let server = upstream.spec(transport, "good");
        let pool = Pool::new(config(dir.path()));
        let posts = || {
            let post = |request: &&String| request.starts_with("POST ");
            upstream.with(|seen| seen.requests.iter().filter(post).count())
        };

        let failed = echo(&pool, &server, "failed").await;
        assert_eq!(text(&failed), Err(code), "{transport:?}, {fault:?}");
        let sent = posts();
        assert_eq!(sent, connect + CALL, "{transport:?}, {fault:?}: one send");
        let answered = echo(&pool, &server, "next").await;
        assert_eq!(text(&answered), Ok("next"), "{transport:?}, {fault:?}");
        pool.shutdown().await;

        assert_eq!(posts() - sent, next, "{transport:?}, {fault:?}: the next");
    }
}

/// Serves `upstream` over TLS for 127.0.0.1, under a new private authority. Returns the `https`
/// base and the authority's certificate.
async fn behind_tls(upstream: &Upstream) -> (String, String) {
    let key = || rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
    let mut authority = rcgen::CertificateParams::default();
    authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    authority.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    authority
        .distinguished_name
        .push(rcgen::DnType::CommonName, "MCP test authority");
    let authority_key = key();
    let authority = authority.self_signed(&authority_key).expect("an authority");
    let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).expect("a name");
    leaf.use_authority_key_identifier_extension = true;
    let leaf_key = key();
    let leaf = leaf
        .signed_by(&leaf_key, &authority, &authority_key)
        .expect("a server certificate");
    let config = tls::server_config(leaf.pem().as_bytes(), leaf_key.serialize_pem().as_bytes())
        .expect("a TLS server configuration");

    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let address = listener.local_addr().expect("a bound address");
    let plain = upstream.base.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, plain) = (acceptor.clone(), plain.clone());
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                if let Ok(mut plain) = TcpStream::connect(plain).await {
                    let _ = copy_bidirectional(&mut stream, &mut plain).await;
                }
            });
        }
    });
    (format!("https://{address}"), authority.pem())
}

/// A server under a private authority answers only when `SSL_CERT_FILE` names that authority's
/// certificate, and a file that cannot be read fails even a plain `http` connect.
///
/// Each case runs in a process of its own, this test again, because the variable would reach
/// every other test here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_authority_is_trusted_only_through_ssl_cert_file() {
    const CASE: &str = "GOBBY_TEST_MCP_TRUST_CASE";
    if let Ok(case) = std::env::var(CASE) {
        return trust_case(&case).await;
    }
    let dir = tempfile::tempdir().expect("a certificate directory");
    for (case, file) in [
        ("trusted", Some("authority.pem")),
        ("unset", None),
        ("unreadable", Some("missing.pem")),
    ] {
        let mut child = tokio::process::Command::new(std::env::current_exe().expect("this binary"));
        child
            .args([
                "--exact",
                "mcp_client_http::a_private_authority_is_trusted_only_through_ssl_cert_file",
            ])
            .env(CASE, case)
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        if let Some(file) = file {
            child.env("SSL_CERT_FILE", dir.path().join(file));
        }
        let output = child.output().await.expect("a finished child");
        let ran = String::from_utf8_lossy(&output.stdout).contains("1 passed");
        assert!(output.status.success() && ran, "{case}: the child passes");
    }
}

async fn trust_case(case: &str) {
    let dir = log_dir();
    let upstream = Upstream::start("good").await;
    let (https, authority) = behind_tls(&upstream).await;
    let base = match case {
        "unreadable" => &upstream.base,
        _ => &https,
    };
    let trusted = case == "trusted";
    if trusted {
        let file = std::env::var_os("SSL_CERT_FILE").expect("the parent names the file");
        std::fs::write(file, authority).expect("the authority's certificate");
    }
    let pool = Pool::new(config(dir.path()));
    for transport in BOTH {
        let mut server = upstream.spec(transport, "good");
        server.url = server.url.map(|url| url.replace(&upstream.base, base));
        let reply = echo(&pool, &server, "hello").await;
        assert_eq!(text(&reply).ok(), trusted.then_some("hello"));
    }
    pool.shutdown().await;
    let reached = upstream.with(|seen| !seen.requests.is_empty());
    assert_eq!(reached, trusted, "only a trusted server is sent a request");
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// 1.3.4: one thread, so the thread's subscriber sees every task the pool spawns.
#[tokio::test]
async fn spec_secrets_stay_out_of_status_errors_and_logs() {
    const BEARER: &str = "sentinel-bearer-5d1c";
    const ENV: &str = "sentinel-env-93ab";
    const QUERY: &str = "key=sentinel-query-e07f";
    let dir = log_dir();
    let upstream = Upstream::start(BEARER).await;
    let pool = Pool::new(config(dir.path()));
    let [http, sse] = BOTH.map(|transport| {
        let mut server = upstream.spec(transport, BEARER);
        server.url = server.url.map(|url| format!("{url}?{QUERY}"));
        server
    });
    let stdio = ServerSpec {
        id: "stdio".to_owned(),
        transport: Transport::Stdio,
        command: Some(FIXTURE.to_owned()),
        env: BTreeMap::from([("SENTINEL".to_owned(), ENV.to_owned())]),
        url: None,
        headers: BTreeMap::new(),
        ..http.clone()
    };

    // Delivery. This reply may carry the env value, so it precedes the capture.
    let getenv = call("env", &stdio, "getenv", json!({"name": "SENTINEL"}));
    let delivered = pool.request(getenv).await;
    assert!(
        text(&delivered).is_ok_and(|text| text.contains(ENV)),
        "the stdio server receives the env value"
    );
    pool.disconnect(None).await;

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    tracing::info!("the capture is live");

    let mut printed = Vec::new();
    for server in [&http, &sse, &stdio] {
        let whoami = call("who", server, "whoami", json!({}));
        printed.push(format!("{server:?} {whoami:?}"));
        let reply = pool.request(whoami).await;
        assert!(
            text(&reply).is_ok(),
            "{:?}: whoami answers",
            server.transport
        );
        printed.push(format!("{reply:?} {}", json!(reply)));
    }
    assert_eq!(
        upstream.with(|seen| seen.rejected),
        0,
        "both HTTP transports deliver the bearer"
    );
    let queried = upstream.with(|seen| {
        let opened = |request: &String| !request.ends_with(ENDPOINT);
        let mut to_the_url = seen.requests.iter().filter(|request| opened(request));
        to_the_url.all(|request| request.ends_with(QUERY))
    });
    assert!(queried, "both HTTP transports deliver the URL's query");
    printed.push(format!("{:?}", pool.status()));

    // The server now refuses the sentinel bearer.
    upstream.with(|seen| seen.bearer = "other".to_owned());
    for server in [&http, &sse] {
        let reply = echo(&pool, server, "refused").await;
        assert_eq!(text(&reply), Err(McpErrorCode::Unauthorized));
        printed.push(format!("{reply:?} {}", json!(reply)));
    }

    // Nothing listens on this port, and nothing is at this path.
    let closed = &format!("http://127.0.0.1:9/?{QUERY}");
    let unlaunchable = ServerSpec {
        id: "unlaunchable".to_owned(),
        command: Some(dir.path().join("absent").display().to_string()),
        ..stdio.clone()
    };
    for (id, server) in [
        ("closed-http", remote(Transport::Http, closed, BEARER)),
        ("closed-sse", remote(Transport::Sse, closed, BEARER)),
        ("unlaunchable", unlaunchable),
    ] {
        let server = ServerSpec {
            id: id.to_owned(),
            ..server
        };
        let reply = echo(&pool, &server, id).await;
        assert_eq!(text(&reply), Err(McpErrorCode::ConnectFailed), "{id}");
        printed.push(format!("{reply:?} {}", json!(reply)));
    }
    printed.push(format!("{:?}", pool.status()));
    pool.shutdown().await;

    let log = logs.0.lock().unwrap_or_else(PoisonError::into_inner);
    let log = String::from_utf8_lossy(&log);
    assert!(log.contains("the capture is live"), "logs are captured");
    let query = QUERY.trim_start_matches("key=");
    for (name, sentinel) in [("bearer", BEARER), ("env value", ENV), ("URL query", query)] {
        assert!(
            !log.contains(sentinel),
            "the {name} is in a gdaemon log line"
        );
        assert!(
            !printed.iter().any(|text| text.contains(sentinel)),
            "the {name} is in a status, an error, a reply or a Debug output"
        );
    }
}
