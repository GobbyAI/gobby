//! The external MCP pool's HTTP transports: streamable HTTP and legacy SSE.
//!
//! Each test drives the pool against [`Upstream`], an in-process server that speaks both
//! protocols by hand, so the client is checked against the wire and not against its own library.

use std::collections::BTreeMap;
use std::convert::Infallible;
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
use gobby_daemon::mcp_client::{
    McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");
const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const CHALLENGE: &str = "Bearer resource_metadata=\"https://auth.example/metadata\"";
const SESSION: &str = "session-1";
/// The message endpoint the legacy stream advertises.
const ENDPOINT: &str = "/messages?session=1";
/// Where the server also serves every path, without a redirect.
const MOVED: &str = "/moved";
const BOTH: [Transport; 2] = [Transport::Http, Transport::Sse];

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

/// One streamable HTTP exchange. A tool call is answered as an event stream and everything else
/// as JSON, because a client must take both.
fn streamable(body: &[u8], session: Option<&str>) -> Response {
    let method = serde_json::from_slice::<Value>(body).expect("a JSON-RPC message")["method"]
        .as_str()
        .map(str::to_owned);
    let opening = method.as_deref() == Some("initialize");
    if !opening && session != Some(SESSION) {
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
    let dir = tempfile::tempdir().expect("a log directory");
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
        assert_eq!(posts, 5, "one handshake of two messages serves three calls");
    });
}

// 1.3.2
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_sse_round_trip() {
    let dir = tempfile::tempdir().expect("a log directory");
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
        let dir = tempfile::tempdir().expect("a log directory");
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
}

/// A server cannot send the spec's headers to another origin, by a redirect or by the endpoint
/// it advertises. The other server would accept them, so following either would succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spec_headers_never_leave_the_configured_origin() {
    for (transport, lure) in [
        (Transport::Http, Lure::RedirectedConnect),
        (Transport::Http, Lure::RedirectedCall),
        (Transport::Sse, Lure::RedirectedConnect),
        (Transport::Sse, Lure::RedirectedCall),
        (Transport::Sse, Lure::AdvertisedEndpoint),
    ] {
        let dir = tempfile::tempdir().expect("a log directory");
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
        let dir = tempfile::tempdir().expect("a log directory");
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
    let dir = tempfile::tempdir().expect("a log directory");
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
