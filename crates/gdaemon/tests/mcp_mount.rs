//! The `/mcp` mount through the real front door.
//!
//! The compiled default mount registers no claim row, so a front door built with it answers
//! every request byte for byte as a front door built without the gateway: preflights, auth
//! denials, an unavailable or refused backend, SSE streams, every `/mcp` spelling and the
//! cancel route. The native mount claims exactly `GET`, `POST` and `DELETE /mcp` and
//! `POST /api/mcp/tools/cancel`, after the refusal gate and authentication, on the backend
//! door only. OPTIONS stays unclaimed, but a preflight asking about a claimed method is the
//! front door's own CORS answer, which equals Python's recorded answer byte for byte. An
//! upgrade on either path answers as it does without the mount, except that one on `/mcp`
//! whose credential the front door refuses gets that refusal.
//! The doors here hold no native runtime in their family context. On `/mcp` the native mount
//! relays every admitted request whole, as the fallback does, and gives one answer of its
//! own: the MCP SDK's 413 for a body above 4 MiB, only for an API key or a class A cookie,
//! whose refusals the front door adjudicates. Every other admitted caller relays even when
//! oversize. The cancel route is answered natively: a caller with no bound session gets
//! Python's 409 for an unresolved wrapper caller session, with or without a native runtime.
//! This file pins that 409 without a native runtime; the row with one is in the
//! interception tests, `mcp_intercept.rs`. With a bound session and a native runtime it answers 200
//! `{"cancelled": <bool>}`, 422 for a body naming no call id, 400 for a body broken in
//! transit and the SDK's 413 above 4 MiB. The 200, the 400 and the 413 are pinned in
//! `mcp_cancel.rs`, the 200 also in the surface's unit tests, and the 422 in those unit tests.
//! Only a bound caller with no native runtime is relayed.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fixture_database::migrated_database;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use bytes::Bytes;
use futures_util::stream;
use gobby_core::admission::{AgentClaims, LOGIN_GUIDANCE, REQUEST_REJECTED};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RunMode;
use gobby_core::family::{BackendStatus, LeaseState};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SessionCookieVerifier, token_hash,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteFamily, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::state::RuntimeState;
use gobby_test_support::corpus_v2::RESPONSE_HEADER_ALLOWLIST;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::http_replay::body_placeholders::expand_body_placeholders;

/// An origin Python's default CORS configuration allows.
const ORIGIN: &str = "http://localhost:5173";

const HOST: &str = "127.0.0.1:60887";

/// A loopback peer, which break-glass needs.
const PEER: &str = "127.0.0.1:4000";

/// A peer off this host.
const REMOTE_PEER: &str = "192.0.2.10:4000";

/// The MCP SDK's request body cap.
const BODY_CAP: usize = 4 * 1024 * 1024;

/// The SDK's answer to a body above the cap.
const TOO_LARGE: &str = "Request body too large";

/// The `Date` the stub backend sends, so two runs of one request answer the same bytes.
const FIXED_DATE: &str = "Thu, 26 Nov 2026 00:00:00 GMT";

/// The session id the stub backend issues on every initialize.
const STUB_SESSION: &str = "stub-session-1";

/// The protocol version the recorder negotiates.
const PROTOCOL: &str = "2025-06-18";

const BREAK_GLASS: &str = "fixture-break-glass-credential";

/// A class B cookie, which the compiled default declines and proxies: the class B prefix
/// and a fixture token.
fn class_b_cookie() -> String {
    format!("gobby_session={BROWSER_COOKIE_PREFIX}fixture.token")
}

const CANCEL: &str = "/api/mcp/tools/cancel";

/// Python's answer to a wrapper call whose caller session does not resolve: FastAPI's
/// rendering of the 409 HTTPException raised at request_context.py:49-58, with no terminal
/// context header seen.
const SESSION_REQUIRED: &str = "{\"detail\":{\"success\":false,\"error_code\":\"SESSION_REQUIRED\",\"error\":\"Wrapper caller session could not be resolved\",\"terminal_context_seen\":false}}";

/// A gateway row: `path` exactly, after the refusal gate and authentication, from any peer.
const fn gateway_row(method: Option<Method>, path: &'static str, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The gateway's `/mcp` upgrade row, on every method.
const MCP_UPGRADE_ROW: RouteClaim = gateway_row(None, "/mcp", Kind::UpgradeOnly);

/// The gateway's `/mcp` row for one of the methods the SDK serves.
const fn mcp_row(method: Method) -> RouteClaim {
    gateway_row(Some(method), "/mcp", Kind::Any)
}

/// The gateway's cancel upgrade row.
const CANCEL_UPGRADE_ROW: RouteClaim = gateway_row(Some(Method::POST), CANCEL, Kind::UpgradeOnly);

/// The gateway's cancel row.
const CANCEL_ROW: RouteClaim = gateway_row(Some(Method::POST), CANCEL, Kind::Any);

/// The four claim phases in the order a request passes them.
const PHASES: [(Gate, Credential); 4] = [
    (Gate::BeforeRefusal, Credential::Unchecked),
    (Gate::BeforeRefusal, Credential::AfterAuthenticate),
    (Gate::AfterRefusal, Credential::Unchecked),
    (Gate::AfterRefusal, Credential::AfterAuthenticate),
];

/// How a front door is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mount {
    /// Without the gateway.
    Unmounted,
    /// With the explicit Proxy mount.
    Proxy,
    /// With the native mount.
    Native,
}

impl Mount {
    fn families(self) -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
        match self {
            Mount::Unmounted => FAMILIES.to_vec(),
            Mount::Proxy => GatewayMount::Proxy.families(FAMILIES),
            Mount::Native => GatewayMount::Native.families(FAMILIES),
        }
    }
}

/// Accepts any well-formed key and names one fixed identity.
struct AnyKey;

impl KeyResolver for AnyKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            }))
        })
    }
}

fn auth(resolver: bool) -> Arc<AuthState> {
    let resolver: Option<Arc<dyn KeyResolver>> = resolver.then(|| Arc::new(AnyKey) as _);
    Arc::new(AuthState::new("boot-secret".into(), resolver, PathBuf::new()).expect("auth state"))
}

/// The key [`agent_bearer`] is signed with.
const SIGNING_KEY: [u8; 32] = [7; 32];

/// Hub state under which every agent capability is live and no session reference resolves.
struct EveryAgentLive;

impl AgentAuthority for EveryAgentLive {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

/// A Gobby home holding [`SIGNING_KEY`] as the capability signing key. The test that makes
/// it holds it for as long as its doors serve, and the directory is removed when it drops.
fn signing_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
    home
}

/// The listener state every door starts from: a resolver for every key, and agent bearers
/// verified with [`SIGNING_KEY`], read from `home`, against hub state under which every
/// capability is live.
fn base_state(backend: SocketAddr, home: &tempfile::TempDir) -> FrontDoorState {
    FrontDoorState::new(backend, BackendState::Down, auth(true))
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Arc::new(EveryAgentLive))
}

fn table(mount: Mount, state: &FrontDoorState) -> RouteTable {
    RouteTable::new(&mount.families(), &BTreeMap::new(), state)
}

fn door(mount: Mount, state: FrontDoorState) -> FrontDoor {
    let table = table(mount, &state);
    FrontDoor::new(state, table)
}

/// A runtime whose backend status and lease state are fixed.
fn runtime(backend: BackendStatus, lease: LeaseState) -> Arc<RuntimeState> {
    let (backend_tx, backend_rx) = watch::channel(backend);
    let (lease_tx, lease_rx) = watch::channel(lease);
    // The senders stay alive for the test process, so the receivers never read closed.
    std::mem::forget((backend_tx, lease_tx));
    Arc::new(RuntimeState {
        mode: RunMode::Hub,
        lease: None,
        lease_state: Some(lease_rx),
        backend: backend_rx,
        backend_wait: watch::channel(None).1,
        write_token: Default::default(),
        terminal_route: Default::default(),
    })
}

/// What a dormancy row changes on the listener state.
type Configure = fn(FrontDoorState) -> FrontDoorState;

fn keep(state: FrontDoorState) -> FrontDoorState {
    state
}

/// Names no identity for any key, as the hub does for a well-formed key it does not hold.
struct NoKey;

impl KeyResolver for NoKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Ok(None) })
    }
}

fn refusing_resolver(state: FrontDoorState) -> FrontDoorState {
    let resolver: Arc<dyn KeyResolver> = Arc::new(NoKey);
    let auth = AuthState::new("boot-secret".into(), Some(resolver), PathBuf::new());
    FrontDoorState {
        auth: Arc::new(auth.expect("auth state")),
        ..state
    }
}

fn no_resolver(state: FrontDoorState) -> FrontDoorState {
    FrontDoorState {
        auth: auth(false),
        ..state
    }
}

/// A backend address nothing listens on.
fn unreachable_backend(state: FrontDoorState) -> FrontDoorState {
    FrontDoorState {
        target: SocketAddr::from(([127, 0, 0, 1], 1)),
        ..state
    }
}

fn refused_backend(state: FrontDoorState) -> FrontDoorState {
    let refused = BackendStatus::Refused {
        reason: "fixture refusal".into(),
    };
    FrontDoorState {
        runtime: Some(runtime(refused, LeaseState::Active)),
        ..state
    }
}

fn standby(state: FrontDoorState) -> FrontDoorState {
    FrontDoorState {
        runtime: Some(runtime(
            BackendStatus::Starting { pid: 1 },
            LeaseState::Standby,
        )),
        ..state
    }
}

/// A Gobby home whose owner-only break-glass credential is [`BREAK_GLASS`].
fn break_glass_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.path().join("break_glass"))
        .expect("create the credential file");
    file.write_all(BREAK_GLASS.as_bytes())
        .expect("write the credential file");
    home
}

fn bearer_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

/// A well-signed agent bearer that is live for years, as a seat token is.
fn agent_bearer() -> String {
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: "4a000000-0000-4000-8000-000000000001",
            project_id: "4b000000-0000-4000-8000-000000000001",
            machine_id: "4c000000-0000-4000-8000-000000000001",
            iat: 1_700_000_000,
            exp: 4_000_000_000,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    );
    format!("Bearer {token}")
}

/// What one request the stub backend received: method, raw target, every header in order,
/// and the body's length and digest.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Received {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body_len: usize,
    body_digest: u64,
}

type Seen = Arc<Mutex<Vec<Received>>>;

type StubBody = BoxBody<Bytes, Infallible>;

/// FNV-1a over the body, enough to tell two relayed bodies apart.
fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn full(bytes: impl Into<Bytes>) -> StubBody {
    Full::new(bytes.into()).boxed()
}

/// The stub backend's answer. A JSON-RPC request gets an SSE reply naming its method (an
/// initialize also gets a session id), a notification gets 202, a GET asking for an event
/// stream gets a two-event stream, and anything else gets a JSON summary of the request.
fn stub_answer(
    method: &Method,
    headers: &HeaderMap,
    target: &str,
    body: &[u8],
) -> Response<StubBody> {
    let builder = Response::builder()
        .header("date", FIXED_DATE)
        .header("server", "uvicorn");
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .filter(|message| message.get("jsonrpc").is_some());
    if let Some(message) = message {
        let rpc = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(id) = message.get("id") else {
            return builder
                .status(202)
                .body(full(Bytes::new()))
                .expect("a reply");
        };
        let (builder, result) = if rpc == "initialize" {
            (
                builder.header("mcp-session-id", STUB_SESSION),
                json!({"protocolVersion": PROTOCOL, "capabilities": {}, "serverInfo": {"name": "stub", "version": "1"}}),
            )
        } else {
            let text = format!("{rpc} {} bytes", body.len());
            (
                builder,
                json!({"content": [{"type": "text", "text": text}], "isError": false}),
            )
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        return builder
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache, no-transform")
            .body(full(format!("event: message\ndata: {reply}\n\n")))
            .expect("a reply");
    }
    let wants_stream = headers
        .get("accept")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/event-stream"));
    if *method == Method::GET && wants_stream {
        let frames = [
            "event: message\ndata: {\"n\":1}\n\n",
            "event: message\ndata: {\"n\":2}\n\n",
        ]
        .map(|frame| Ok::<_, Infallible>(Frame::data(Bytes::from_static(frame.as_bytes()))));
        return builder
            .header("content-type", "text/event-stream")
            .body(StreamBody::new(stream::iter(frames)).boxed())
            .expect("a stream");
    }
    let summary = json!({"method": method.as_str(), "target": target, "body_bytes": body.len()});
    builder
        .header("content-type", "application/json")
        .body(full(summary.to_string()))
        .expect("a summary")
}

/// A backend that reads every body whole, records the request, and answers [`stub_answer`].
async fn stub_backend() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        let target = parts
                            .uri
                            .path_and_query()
                            .map_or_else(|| parts.uri.path().to_owned(), ToString::to_string);
                        record.lock().expect("backend record").push(Received {
                            method: parts.method.to_string(),
                            target: target.clone(),
                            headers: header_pairs(&parts.headers),
                            body_len: body.len(),
                            body_digest: digest(&body),
                        });
                        Ok::<_, Infallible>(stub_answer(
                            &parts.method,
                            &parts.headers,
                            &target,
                            &body,
                        ))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    (addr, seen)
}

fn take_seen(seen: &Seen) -> Vec<Received> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// How a request carries its body.
#[derive(Debug, Clone)]
enum Payload {
    Empty,
    /// The bytes, with a declared `content-length`.
    Declared(Vec<u8>),
    /// The bytes in 1 MiB chunks, with no declared length.
    Chunked(Vec<u8>),
}

fn json_rpc(message: &Value) -> Payload {
    Payload::Declared(message.to_string().into_bytes())
}

/// A JSON-RPC `tools/call` padded to `len` bytes, so an oversize body is still a request.
fn padded_call(len: usize) -> Vec<u8> {
    let head = br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"probe","arguments":{"pad":""#;
    let tail = br#""}}}"#;
    let mut body = head.to_vec();
    body.resize(len - tail.len(), b'x');
    body.extend_from_slice(tail);
    body
}

/// One request from the allowed origin to a loopback Host, carrying `pairs` and `payload`.
#[derive(Debug, Clone)]
struct Probe {
    method: Method,
    target: String,
    pairs: Vec<(String, String)>,
    payload: Payload,
    peer: &'static str,
}

impl Probe {
    fn new(method: Method, target: &str, pairs: &[(&str, &str)], payload: Payload) -> Self {
        Self {
            method,
            target: target.to_owned(),
            pairs: pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            payload,
            peer: PEER,
        }
    }

    fn with_peer(mut self, peer: &'static str) -> Self {
        self.peer = peer;
        self
    }

    fn upgrade(&self) -> bool {
        self.pairs.iter().any(|(name, _)| name == "upgrade")
    }

    fn build(&self) -> Request<Body> {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static(HOST));
        // A value is latin-1, as the recorded authorizations are: each character is one byte.
        for (name, value) in &self.pairs {
            let bytes: Vec<u8> = value
                .chars()
                .map(|c| u8::try_from(c).expect("a latin-1 header value"))
                .collect();
            headers.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_bytes(&bytes).expect("a fixture header value"),
            );
        }
        let body = match &self.payload {
            Payload::Empty => Body::empty(),
            Payload::Declared(bytes) => {
                headers.insert("content-length", HeaderValue::from(bytes.len()));
                Body::from(bytes.clone())
            }
            Payload::Chunked(bytes) => {
                let chunks: Vec<Result<Bytes, Infallible>> = bytes
                    .chunks(1024 * 1024)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                Body::from_stream(stream::iter(chunks))
            }
        };
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(&self.target)
            .body(body)
            .expect("a request");
        *request.headers_mut() = headers;
        request
    }
}

/// A response in full: its status, every header in order, and its body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    /// The answer with its headers sorted and `content-length` left out, for comparing with
    /// a literal answer whose framing the transport adds.
    fn literal(mut self) -> Self {
        self.headers.retain(|(name, _)| name != "content-length");
        self.headers.sort();
        self
    }
}

/// What one request observed: the answer and what the backend received for it.
type Observation = (Answer, Vec<Received>);

async fn send(door: &FrontDoor, seen: &Seen, probe: &Probe) -> Observation {
    let peer: SocketAddr = probe.peer.parse().expect("a fixture peer");
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        door.handle(probe.build(), peer, false),
    )
    .await
    .expect("the front door answers");
    let status = response.status().as_u16();
    let headers = header_pairs(response.headers());
    let body = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let answer = Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    (answer, take_seen(seen))
}

/// The headers the front door's CORS layer adds to an answer it makes for [`ORIGIN`].
fn decoration() -> Vec<(String, String)> {
    let mut response = Response::new(Body::empty());
    CorsPolicy::default().decorate(Some(&HeaderValue::from_static(ORIGIN)), &mut response);
    header_pairs(response.headers())
}

/// A literal answer the front door makes itself: `status`, `content-type` when given, the
/// CORS decoration and `body`.
fn front_door_answer(status: u16, content_type: Option<&str>, body: &str) -> Answer {
    let mut headers = decoration();
    if let Some(content_type) = content_type {
        headers.push(("content-type".to_owned(), content_type.to_owned()));
    }
    Answer {
        status,
        headers,
        body: body.to_owned(),
    }
    .literal()
}

/// The SDK's 413, as the front door answers it with the CORS decoration and nothing else.
fn too_large() -> Answer {
    front_door_answer(413, None, TOO_LARGE)
}

/// Python's 401 with the login guidance and `code` for a protected path: `missing_auth`
/// with no credential or a bare `Bearer`, `invalid_token` for a bearer that is neither an
/// agent token nor an API key.
fn login_refusal(code: &str) -> Answer {
    let body = json!({"error": LOGIN_GUIDANCE, "code": code}).to_string();
    front_door_answer(401, Some("application/json"), &body)
}

/// [`login_refusal`] as an upgrade gets it: the front door adds no CORS headers to one.
fn undecorated_login_refusal(code: &str) -> Answer {
    Answer {
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        ..login_refusal(code)
    }
}

/// Python's answers to bearers the front door cannot parse, recorded from Python's own
/// authentication with no front-door proof; the fixture names the capture command.
const UNPARSABLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/unparsable_bearer.json"
));

/// Every `authorization` Python's recording sent to `POST /mcp`, with Python's answer as the
/// front door makes it: the recorded status, content-type and body bytes with the CORS
/// decoration. Each recorded request was refused before it reached the route.
fn pythons_mcp_refusals() -> Vec<(String, Answer)> {
    let document: Value = serde_json::from_str(UNPARSABLE).expect("the recorded fixture");
    let refusals: Vec<(String, Answer)> = document["rows"]
        .as_array()
        .expect("recorded rows")
        .iter()
        .filter(|row| row["role"] == "mcp")
        .map(|row| {
            assert_eq!(
                (&row["method"], &row["path"], &row["reached"]),
                (&json!("POST"), &json!("/mcp"), &json!(false)),
                "a recorded /mcp row is a POST /mcp refused before the route"
            );
            let status = u16::try_from(row["status"].as_u64().expect("a recorded status"))
                .expect("a status code");
            let answer = front_door_answer(
                status,
                row["content_type"].as_str(),
                row["body"].as_str().expect("a recorded body"),
            );
            let authorization = row["authorization"].as_str().expect("a recorded bearer");
            (authorization.to_owned(), answer)
        })
        .collect();
    assert!(
        !refusals.is_empty(),
        "the fixture records POST /mcp bearers"
    );
    refusals
}

/// Every entry of `observed` that differs from `expected`, by label, with both values in
/// brief, so a failure names the rows that differ rather than printing every observation.
fn mismatches<T: PartialEq>(
    observed: &[(String, T)],
    expected: &[(String, T)],
    brief: impl Fn(&T) -> String,
) -> Vec<String> {
    let mut found: Vec<String> = observed
        .iter()
        .zip(expected)
        .filter(|(got, wanted)| got != wanted)
        .map(|((label, got), (wanted_label, wanted))| {
            format!(
                "{label} (wanted {wanted_label}): got {} wanted {}",
                brief(got),
                brief(wanted)
            )
        })
        .collect();
    if observed.len() != expected.len() {
        found.push(format!(
            "{} observations for {} expected",
            observed.len(),
            expected.len()
        ));
    }
    found
}

/// An observation in brief: the status, the start of the body, how many requests Python
/// received, and a digest of the whole observation, so two that differ only in a header or
/// a relayed byte still read differently.
fn brief(observation: &Observation) -> String {
    let (answer, received) = observation;
    let body: String = answer.body.chars().take(60).collect();
    format!(
        "[{} {body:?}, {} relayed, digest {:016x}]",
        answer.status,
        received.len(),
        digest(format!("{observation:?}").as_bytes())
    )
}

/// Every claim phase's row for `probe` on `table`, in phase order.
fn phase_rows(
    table: &RouteTable,
    state: &FrontDoorState,
    probe: &Probe,
) -> Vec<Option<RouteClaim>> {
    let path = probe.target.split('?').next().unwrap_or_default();
    PHASES
        .iter()
        .map(|(gate, credential)| {
            table
                .claimant(
                    state,
                    &probe.method,
                    path,
                    probe.upgrade(),
                    *gate,
                    *credential,
                )
                .map(|(_, claim)| claim.clone())
        })
        .collect()
}

/// The row the after-authenticate phase gives the gateway: `row` there, nothing elsewhere.
fn gateway_phases(row: Option<RouteClaim>) -> Vec<Option<RouteClaim>> {
    vec![None, None, None, row]
}

/// A WebSocket upgrade on `/mcp` with `credential`.
fn upgrade_probe(credential: &[(&str, &str)]) -> Probe {
    let mut pairs = vec![
        ("connection", "upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
    ];
    pairs.extend_from_slice(credential);
    Probe::new(Method::GET, "/mcp", &pairs, Payload::Empty)
}

fn rpc_headers<'a>(credential: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut pairs = vec![
        ("origin", ORIGIN),
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
    ];
    pairs.extend_from_slice(credential);
    pairs
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "gobby-contract-recorder", "version": "1"}
        }
    })
}

/// Only the native mount registers rows, all in the after-refusal, after-authenticate
/// phase: `/mcp` for GET, POST and DELETE, the cancel POST, and an upgrade row on each path
/// that wins over its other rows. The compiled default registers none, OPTIONS and the
/// neighbours of `/mcp` stay unclaimed, and on the WebSocket listener door the gateway
/// claims nothing.
#[tokio::test]
async fn only_the_native_mount_claims_the_exact_mcp_and_cancel_rows() {
    let (backend, _seen) = stub_backend().await;
    let signing = signing_home();
    let state = base_state(backend, &signing);
    let mut listener = base_state(backend, &signing);
    listener.ws_listener = true;
    let upgrade = [("connection", "upgrade"), ("upgrade", "websocket")];
    let probes: Vec<(Probe, Option<RouteClaim>)> = vec![
        (
            Probe::new(Method::POST, "/mcp", &[], Payload::Empty),
            Some(mcp_row(Method::POST)),
        ),
        (
            Probe::new(Method::GET, "/mcp", &[], Payload::Empty),
            Some(mcp_row(Method::GET)),
        ),
        (
            Probe::new(Method::DELETE, "/mcp", &[], Payload::Empty),
            Some(mcp_row(Method::DELETE)),
        ),
        (
            Probe::new(Method::OPTIONS, "/mcp", &[], Payload::Empty),
            None,
        ),
        (Probe::new(Method::PUT, "/mcp", &[], Payload::Empty), None),
        (
            Probe::new(Method::POST, "/mcp?x=1", &[], Payload::Empty),
            Some(mcp_row(Method::POST)),
        ),
        (
            Probe::new(Method::GET, "/mcp", &upgrade, Payload::Empty),
            Some(MCP_UPGRADE_ROW),
        ),
        (
            Probe::new(Method::POST, "/mcp", &upgrade, Payload::Empty),
            Some(MCP_UPGRADE_ROW),
        ),
        (
            Probe::new(Method::POST, CANCEL, &[], Payload::Empty),
            Some(CANCEL_ROW),
        ),
        (
            Probe::new(Method::POST, CANCEL, &upgrade, Payload::Empty),
            Some(CANCEL_UPGRADE_ROW),
        ),
        (Probe::new(Method::GET, CANCEL, &[], Payload::Empty), None),
        (Probe::new(Method::POST, "/mcp/", &[], Payload::Empty), None),
        (
            Probe::new(Method::POST, "/mcp/x", &[], Payload::Empty),
            None,
        ),
        (Probe::new(Method::POST, "/mcpx", &[], Payload::Empty), None),
    ];
    let unmounted = table(Mount::Unmounted, &state);
    let proxy = table(Mount::Proxy, &state);
    let native = table(Mount::Native, &state);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (probe, row) in &probes {
        let label = format!(
            "{} {} upgrade={}",
            probe.method,
            probe.target,
            probe.upgrade()
        );
        let without = phase_rows(&unmounted, &state, probe);
        // The explicit Proxy mount claims exactly what no mount claims.
        observed.push((format!("proxy {label}"), phase_rows(&proxy, &state, probe)));
        expected.push((format!("proxy {label}"), without.clone()));
        // The listener door's rows are unchanged by the native mount.
        let listener_without = phase_rows(&unmounted, &listener, probe);
        observed.push((
            format!("listener {label}"),
            phase_rows(&native, &listener, probe),
        ));
        expected.push((format!("listener {label}"), listener_without));
        // The backend door gains the gateway's row where it claims, and nothing elsewhere.
        let wanted = match row {
            Some(row) => gateway_phases(Some(row.clone())),
            None => without,
        };
        observed.push((
            format!("native {label}"),
            phase_rows(&native, &state, probe),
        ));
        expected.push((format!("native {label}"), wanted));
    }
    assert_eq!(
        mismatches(&observed, &expected, |rows| format!("{rows:?}")),
        Vec::<String>::new()
    );
}

/// The Proxy mount answers every dormancy row exactly as a front door built without
/// the gateway, and Python receives the same bytes. On the native mount the same rows relay
/// identically, except that a request with no credential, a bare `Bearer`, or a bearer that
/// is neither an agent token nor an API key, on a claimed path gets the front door's own 401
/// with Python's code and never reaches Python. An upgrade on `/mcp` gets it too, without
/// the CORS headers; an upgrade on the cancel route relays. Where Python's answer to the bearer is recorded, the expected bytes are
/// that recording. The native preflight is pinned by its own test.
#[tokio::test]
async fn the_proxy_mount_answers_every_dormancy_row_byte_identically_to_no_mount() {
    let (backend, seen) = stub_backend().await;
    let signing = signing_home();
    let key = bearer_key();
    let agent = agent_bearer();
    let call = json_rpc(
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}}),
    );
    let api = rpc_headers(&[("authorization", key.as_str())]);
    let sse = [
        ("origin", ORIGIN),
        ("accept", "text/event-stream"),
        ("mcp-session-id", STUB_SESSION),
        ("authorization", key.as_str()),
    ];
    let cancel_body = json_rpc(&json!({"call_id": "fixture-call"}));
    let recorded = pythons_mcp_refusals();
    let recorded_labels: Vec<String> = recorded
        .iter()
        .map(|(authorization, _)| format!("recorded bearer {authorization:?}"))
        .collect();
    // Each row: a label, the listener state, the request, and the front door's own answer
    // when the native mount refuses the request rather than relaying it.
    let mut rows: Vec<(&str, Configure, Probe, Option<Answer>)> = vec![
        (
            "preflight with origin",
            keep,
            Probe::new(
                Method::OPTIONS,
                "/mcp",
                &[
                    ("origin", ORIGIN),
                    ("access-control-request-method", "POST"),
                ],
                Payload::Empty,
            ),
            None,
        ),
        (
            "malformed api key",
            keep,
            Probe::new(
                Method::POST,
                "/mcp",
                &rpc_headers(&[("authorization", "Bearer not-a-key")]),
                call.clone(),
            ),
            Some(login_refusal("invalid_token")),
        ),
        (
            "well-formed api key the resolver refuses",
            refusing_resolver,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "no key resolver",
            no_resolver,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "backend unavailable",
            unreachable_backend,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "refused backend",
            refused_backend,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "standby",
            standby,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "sse stream",
            keep,
            Probe::new(Method::GET, "/mcp", &sse, Payload::Empty),
            None,
        ),
        (
            "upgrade with no credential",
            keep,
            upgrade_probe(&[]),
            Some(undecorated_login_refusal("missing_auth")),
        ),
        (
            "upgrade with a malformed api key",
            keep,
            upgrade_probe(&[("authorization", "Bearer not-a-key")]),
            Some(undecorated_login_refusal("invalid_token")),
        ),
        (
            "cancel upgrade with no credential",
            keep,
            Probe {
                method: Method::POST,
                target: CANCEL.to_owned(),
                ..upgrade_probe(&[])
            },
            None,
        ),
        (
            "upgrade with an api key the resolver refuses",
            refusing_resolver,
            upgrade_probe(&[("authorization", key.as_str())]),
            None,
        ),
        (
            "agent bearer",
            keep,
            Probe::new(
                Method::POST,
                "/mcp",
                &rpc_headers(&[("authorization", agent.as_str())]),
                call.clone(),
            ),
            None,
        ),
        (
            "no credential",
            keep,
            Probe::new(Method::POST, "/mcp", &rpc_headers(&[]), call.clone()),
            Some(login_refusal("missing_auth")),
        ),
        (
            "/mcp",
            keep,
            Probe::new(Method::POST, "/mcp", &api, call.clone()),
            None,
        ),
        (
            "/mcp?x=1",
            keep,
            Probe::new(Method::POST, "/mcp?x=1", &api, call.clone()),
            None,
        ),
        (
            "/mcp/",
            keep,
            Probe::new(Method::POST, "/mcp/", &api, call.clone()),
            None,
        ),
        (
            "/mcp/x",
            keep,
            Probe::new(Method::POST, "/mcp/x", &api, call.clone()),
            None,
        ),
        (
            "/%6Dcp",
            keep,
            Probe::new(Method::POST, "/%6Dcp", &api, call.clone()),
            None,
        ),
        (
            "cancel with an api key",
            keep,
            Probe::new(Method::POST, CANCEL, &api, cancel_body.clone()),
            Some(front_door_answer(
                409,
                Some("application/json"),
                SESSION_REQUIRED,
            )),
        ),
        (
            "cancel with an agent bearer",
            keep,
            Probe::new(
                Method::POST,
                CANCEL,
                &rpc_headers(&[("authorization", agent.as_str())]),
                cancel_body.clone(),
            ),
            None,
        ),
        (
            "cancel with no credential",
            keep,
            Probe::new(Method::POST, CANCEL, &rpc_headers(&[]), cancel_body),
            Some(login_refusal("missing_auth")),
        ),
    ];
    // Every bearer Python's recording sent to POST /mcp: the native mount answers each with
    // Python's recorded bytes.
    for ((authorization, answer), label) in recorded.iter().zip(&recorded_labels) {
        rows.push((
            label.as_str(),
            keep,
            Probe::new(
                Method::POST,
                "/mcp",
                &rpc_headers(&[("authorization", authorization.as_str())]),
                call.clone(),
            ),
            Some(answer.clone()),
        ));
    }
    let mut dormant = Vec::new();
    let mut dormant_expected = Vec::new();
    let mut native = Vec::new();
    let mut native_expected = Vec::new();
    for (label, configure, probe, refused_natively) in &rows {
        let without = send(
            &door(Mount::Unmounted, configure(base_state(backend, &signing))),
            &seen,
            probe,
        )
        .await;
        let with_proxy = send(
            &door(Mount::Proxy, configure(base_state(backend, &signing))),
            &seen,
            probe,
        )
        .await;
        dormant.push((label.to_string(), with_proxy));
        dormant_expected.push((label.to_string(), without.clone()));
        // The native mount refuses an agent bearer before Python: on `/mcp` that refusal is
        // pinned by its own test, and on the cancel route the agent bearer's answers are
        // pinned by the door test in `mcp_cancel.rs`. The native
        // preflight is the front door's own answer, pinned against Python's recording by
        // its own test.
        // Every other row relays as the fallback does, or is answered natively: a cancel
        // from a caller with no bound session gets Python's unbound-wrapper 409.
        if matches!(
            *label,
            "agent bearer" | "cancel with an agent bearer" | "preflight with origin"
        ) {
            continue;
        }
        let (answer, received) = send(
            &door(Mount::Native, configure(base_state(backend, &signing))),
            &seen,
            probe,
        )
        .await;
        if let Some(refusal) = refused_natively {
            native.push((label.to_string(), (answer.literal(), received)));
            native_expected.push((label.to_string(), (refusal.clone(), Vec::new())));
        } else {
            native.push((label.to_string(), (answer, received)));
            native_expected.push((label.to_string(), without));
        }
    }
    assert_eq!(
        mismatches(&dormant, &dormant_expected, brief),
        Vec::<String>::new(),
        "the explicit Proxy mount matches the unmounted front door"
    );
    assert_eq!(
        mismatches(&native, &native_expected, brief),
        Vec::<String>::new(),
        "the native mount relays, or refuses before Python"
    );
}

/// Every landed `/mcp` HTTP contract case, as its recorder sends it (initialize, the
/// initialized notification, then the call on the issued session), with an API key,
/// break-glass, and a class B cookie the compiled default declines. Each answer and each
/// relayed request on the native mount equals the unmounted front door's, and the gateway's
/// row claims every one of them. Upgrades on `/mcp` are spliced as without the mount on
/// either door.
#[tokio::test]
async fn the_native_mount_relays_every_landed_mcp_case_as_the_fallback_does() {
    let (backend, seen) = stub_backend().await;
    let signing = signing_home();
    let home = break_glass_home();
    let key = bearer_key();
    let class_b = class_b_cookie();
    let configure = |state: FrontDoorState| state.with_credential_home(home.path().to_owned());
    let state = configure(base_state(backend, &signing));
    let unmounted = door(Mount::Unmounted, configure(base_state(backend, &signing)));
    let native = door(Mount::Native, configure(base_state(backend, &signing)));
    let native_table = table(Mount::Native, &state);
    let credentials: [(&str, Vec<(&str, &str)>); 3] = [
        ("api key", vec![("authorization", key.as_str())]),
        ("break-glass", vec![("x-gobby-break-glass", BREAK_GLASS)]),
        ("class B cookie", vec![("cookie", class_b.as_str())]),
    ];
    let cases = landed_cases();
    assert!(!cases.is_empty(), "the corpus holds /mcp HTTP cases");
    let mut probes = Vec::new();
    for (credential, pairs) in &credentials {
        for (name, call) in &cases {
            for (step, probe) in session_probes(pairs, call).into_iter().enumerate() {
                probes.push((format!("{credential} {name} step {step}"), probe));
            }
        }
    }
    let upgrade = [
        ("connection", "upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
        ("authorization", key.as_str()),
    ];
    probes.push((
        "upgrade on /mcp".to_owned(),
        Probe::new(Method::GET, "/mcp", &upgrade, Payload::Empty),
    ));
    let mut answers = Vec::new();
    let mut expected = Vec::new();
    let mut claimed = Vec::new();
    for (label, probe) in &probes {
        let without = send(&unmounted, &seen, probe).await;
        let with = send(&native, &seen, probe).await;
        answers.push((label.clone(), with));
        expected.push((label.clone(), without));
        let row = phase_rows(&native_table, &state, probe).pop().flatten();
        let wanted = if probe.upgrade() {
            MCP_UPGRADE_ROW
        } else {
            mcp_row(probe.method.clone())
        };
        claimed.push((label.clone(), row == Some(wanted)));
    }
    // The WebSocket listener door: an upgrade falls through to the splice and a plain
    // request gets the listener's 426, as without the mount.
    let listener = |mount| {
        let mut state = configure(base_state(backend, &signing));
        state.ws_listener = true;
        door(mount, state)
    };
    for (label, probe) in [
        (
            "listener upgrade",
            Probe::new(Method::GET, "/mcp", &upgrade, Payload::Empty),
        ),
        (
            "listener plain request",
            Probe::new(
                Method::POST,
                "/mcp",
                &rpc_headers(&[("authorization", key.as_str())]),
                json_rpc(&initialize()),
            ),
        ),
    ] {
        let without = send(&listener(Mount::Unmounted), &seen, &probe).await;
        answers.push((
            label.to_owned(),
            send(&listener(Mount::Native), &seen, &probe).await,
        ));
        expected.push((label.to_owned(), without));
    }
    assert_eq!(
        mismatches(&answers, &expected, brief),
        Vec::<String>::new(),
        "every request relays as the fallback relays it"
    );
    let unclaimed: Vec<&String> = claimed
        .iter()
        .filter(|(_, claimed)| !claimed)
        .map(|(label, _)| label)
        .collect();
    assert_eq!(
        unclaimed.iter().take(3).collect::<Vec<_>>(),
        Vec::<&&String>::new(),
        "the gateway's row claims every request: {} of {} unclaimed",
        unclaimed.len(),
        claimed.len()
    );
}

/// The landed `kind: mcp` cases recorded over HTTP, by name, each with its `tools/call`.
fn landed_cases() -> Vec<(String, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let mut cases = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the v3 corpus") {
        let path = entry.expect("a corpus entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a corpus case");
        let Ok(case) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let invocation = &case["invocation"];
        if case["kind"] != "mcp" || invocation["transport"] != "http" {
            continue;
        }
        let call = landed_call(invocation);
        cases.push((case["name"].as_str().unwrap_or_default().to_owned(), call));
    }
    cases.sort_by(|left, right| left.0.cmp(&right.0));
    cases
}

/// The `tools/call` a landed case's invocation sends, every body placeholder expanded.
fn landed_call(invocation: &Value) -> Value {
    let (invocation, _, _) = expand_body_placeholders(invocation, Value::Null)
        .expect("the invocation's placeholders expand");
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": invocation["tool"], "arguments": invocation["arguments"]}
    })
}

#[test]
fn a_landed_call_carries_its_body_placeholders_expanded() {
    let call = landed_call(&json!({
        "tool": "synthetic_tool",
        "arguments": {"cursor": {"@b64json": {"p": "x"}}, "text": "@large_body:40@"},
    }));

    assert_eq!(
        call["params"]["arguments"],
        json!({"cursor": "eyJwIjoieCJ9", "text": "synthetic large body text. synthetic lar"})
    );
}

/// The recorder's three requests for one call, with `credential` on each.
fn session_probes(credential: &[(&str, &str)], call: &Value) -> Vec<Probe> {
    let headers = rpc_headers(credential);
    let mut session = headers.clone();
    session.push(("mcp-session-id", STUB_SESSION));
    session.push(("mcp-protocol-version", PROTOCOL));
    vec![
        Probe::new(Method::POST, "/mcp", &headers, json_rpc(&initialize())),
        Probe::new(
            Method::POST,
            "/mcp",
            &session,
            json_rpc(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
        ),
        Probe::new(Method::POST, "/mcp", &session, json_rpc(call)),
    ]
}

/// The oversize rows one credential sends: POST, GET and DELETE, each with a declared
/// length and with a chunked body, one byte above the cap.
fn oversize_rows(credential: &[(&str, &str)]) -> Vec<(String, Probe)> {
    let body = padded_call(BODY_CAP + 1);
    let mut rows = Vec::new();
    for method in [Method::POST, Method::GET, Method::DELETE] {
        for (shape, payload) in [
            ("declared", Payload::Declared(body.clone())),
            ("chunked", Payload::Chunked(body.clone())),
        ] {
            rows.push((
                format!("{method} {shape}"),
                Probe::new(method.clone(), "/mcp", &rpc_headers(credential), payload),
            ));
        }
    }
    rows
}

/// For an API key, a body one byte above 4 MiB gets the SDK's 413 on every method, declared
/// or streamed, on `/mcp`, `/mcp?x=1` and `/%6Dcp`, with the CORS decoration and nothing
/// reaching Python. A body of exactly 4 MiB relays, and so does an oversize body on a path
/// the gateway does not claim. Break-glass and a declined class B cookie relay whole even
/// when oversize.
#[tokio::test]
async fn the_native_mount_answers_413_above_4_mib_only_for_an_api_key() {
    let (backend, seen) = stub_backend().await;
    let signing = signing_home();
    let home = break_glass_home();
    let key = bearer_key();
    let configure = |state: FrontDoorState| state.with_credential_home(home.path().to_owned());
    let unmounted = door(Mount::Unmounted, configure(base_state(backend, &signing)));
    let native = door(Mount::Native, configure(base_state(backend, &signing)));
    let api = [("authorization", key.as_str())];
    let oversize = padded_call(BODY_CAP + 1);
    let mut refused: Vec<(String, Probe)> = oversize_rows(&api);
    for target in ["/mcp?x=1", "/%6Dcp"] {
        refused.push((
            format!("POST {target}"),
            Probe::new(
                Method::POST,
                target,
                &rpc_headers(&api),
                Payload::Declared(oversize.clone()),
            ),
        ));
    }
    let mut relayed: Vec<(String, Probe)> = vec![(
        "POST exactly 4 MiB".to_owned(),
        Probe::new(
            Method::POST,
            "/mcp",
            &rpc_headers(&api),
            Payload::Declared(padded_call(BODY_CAP)),
        ),
    )];
    for target in ["/mcp/", "/mcp/x"] {
        relayed.push((
            format!("POST {target} oversize"),
            Probe::new(
                Method::POST,
                target,
                &rpc_headers(&api),
                Payload::Declared(oversize.clone()),
            ),
        ));
    }
    let class_b = class_b_cookie();
    for (credential, pairs) in [
        ("break-glass", [("x-gobby-break-glass", BREAK_GLASS)]),
        ("class B cookie", [("cookie", class_b.as_str())]),
    ] {
        for (label, probe) in oversize_rows(&pairs) {
            relayed.push((format!("{credential} {label}"), probe));
        }
    }
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, probe) in &relayed {
        let without = send(&unmounted, &seen, probe).await;
        observed.push((label.clone(), send(&native, &seen, probe).await));
        expected.push((label.clone(), without));
    }
    for (label, probe) in &refused {
        let (answer, received) = send(&native, &seen, probe).await;
        observed.push((label.clone(), (answer.literal(), received)));
        expected.push((label.clone(), (too_large(), Vec::new())));
    }
    assert_eq!(
        mismatches(&observed, &expected, brief),
        Vec::<String>::new()
    );
}

/// On the native mount an agent bearer on `/mcp` is refused by the front door with the
/// answer Python gives it there: `/mcp` has no agent capability row, so a live agent token is
/// refused 401 `route_not_permitted` with Python's message for a capability rejection, and
/// nothing reaches Python.
#[tokio::test]
async fn an_agent_bearer_on_the_native_mount_gets_pythons_route_not_permitted_refusal() {
    let (backend, seen) = stub_backend().await;
    let signing = signing_home();
    let native = door(Mount::Native, base_state(backend, &signing));
    let agent = agent_bearer();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}});
    let probe = Probe::new(
        Method::POST,
        "/mcp",
        &rpc_headers(&[("authorization", agent.as_str())]),
        json_rpc(&call),
    );
    let (answer, received) = send(&native, &seen, &probe).await;
    let body = json!({"error": REQUEST_REJECTED, "code": "route_not_permitted"}).to_string();
    assert_eq!(
        (answer.literal(), received),
        (
            front_door_answer(401, Some("application/json"), &body),
            Vec::new()
        )
    );
}

/// The prefix of the headers a case that keeps its CORS headers adds after the corpus's
/// response header allowlist.
const CORS_HEADER_PREFIX: &str = "access-control-";

/// The `vary` Python's CORS layer sends on a preflight, which the recorder does not keep.
const PYTHON_PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, \
     Access-Control-Request-Headers, Access-Control-Request-Private-Network";

/// Python's recorded answers to a preflight on `/mcp`, one for each method a native row
/// serves, by case name.
fn recorded_preflights() -> Vec<(String, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    ["post", "get", "delete"]
        .iter()
        .map(|method| {
            let name = format!("mcp_http_preflight_{method}_case");
            let path = dir.join(format!("{name}.json"));
            let text = std::fs::read_to_string(&path).expect("a recorded preflight case");
            (name, serde_json::from_str(&text).expect("a JSON case"))
        })
        .collect()
}

/// The request a recorded preflight case sent, with an API key as its credential.
fn recorded_probe(case: &Value, key: &str) -> Probe {
    let request = &case["request"];
    let mut pairs: Vec<(String, String)> = request["headers"]
        .as_object()
        .expect("recorded request headers")
        .iter()
        .map(|(name, value)| {
            let value = value.as_str().expect("a header value");
            (name.to_ascii_lowercase(), value.to_owned())
        })
        .collect();
    pairs.push(("authorization".to_owned(), key.to_owned()));
    let borrowed: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let method = request["method"].as_str().expect("a recorded method");
    let path = request["path"].as_str().expect("a recorded path");
    Probe::new(
        Method::from_bytes(method.as_bytes()).expect("a method"),
        path,
        &borrowed,
        Payload::Empty,
    )
}

/// An answer as the case recorder keeps it: the status, the kept headers (sorted by name, as
/// a JSON object compares them), and the body.
fn recorded_view(answer: &Answer) -> (u16, Vec<(String, String)>, String) {
    let mut headers: Vec<(String, String)> = answer
        .headers
        .iter()
        .filter(|(name, _)| {
            RESPONSE_HEADER_ALLOWLIST.contains(&name.as_str())
                || name.starts_with(CORS_HEADER_PREFIX)
        })
        .cloned()
        .collect();
    headers.sort();
    (answer.status, headers, answer.body.clone())
}

/// A recorded case's response in the same shape as [`recorded_view`].
fn recorded_response(case: &Value) -> (u16, Vec<(String, String)>, String) {
    let response = &case["response"];
    let mut headers: Vec<(String, String)> = response["headers"]
        .as_object()
        .expect("recorded response headers")
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().expect("a value").to_owned()))
        .collect();
    headers.sort();
    let status = response["status"].as_u64().expect("a recorded status");
    let body = response["body"].as_str().expect("a recorded text body");
    (
        u16::try_from(status).expect("a status"),
        headers,
        body.to_owned(),
    )
}

/// Every header Python's answer carried, in its order, except the `date` and `server` its
/// HTTP server adds: `vary`, the recorded `access-control-` headers, `content-length` and
/// `content-type`.
fn python_preflight_headers(case: &Value) -> Vec<(String, String)> {
    let response = &case["response"];
    let header = |name: &str| {
        let value = response["headers"][name]
            .as_str()
            .expect("a recorded header");
        (name.to_owned(), value.to_owned())
    };
    let body = response["body"].as_str().expect("a recorded text body");
    vec![
        ("vary".to_owned(), PYTHON_PREFLIGHT_VARY.to_owned()),
        header("access-control-allow-methods"),
        header("access-control-max-age"),
        header("access-control-allow-credentials"),
        header("access-control-allow-origin"),
        ("content-length".to_owned(), body.len().to_string()),
        header("content-type"),
    ]
}

/// A preflight on `/mcp` asking about a method a native row serves is answered by the front
/// door on the native mount, and that answer equals Python's recorded answer byte for byte,
/// every header included, with nothing reaching Python. The compiled default relays the
/// same preflight exactly as a front door built without the gateway.
#[tokio::test]
async fn a_preflight_on_mcp_gets_pythons_recorded_answer_on_the_native_mount() {
    let (backend, seen) = stub_backend().await;
    let signing = signing_home();
    let key = bearer_key();
    let unmounted = door(Mount::Unmounted, base_state(backend, &signing));
    let proxy = door(Mount::Proxy, base_state(backend, &signing));
    let native = door(Mount::Native, base_state(backend, &signing));
    let cases = recorded_preflights();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    let mut relayed = Vec::new();
    let mut relayed_expected = Vec::new();
    for (name, case) in &cases {
        let probe = recorded_probe(case, &key);
        let (answer, received) = send(&native, &seen, &probe).await;
        observed.push((format!("{name} recorded"), recorded_view(&answer)));
        expected.push((format!("{name} recorded"), recorded_response(case)));
        observed.push((
            format!("{name} every header"),
            (answer.status, answer.headers, answer.body),
        ));
        expected.push((
            format!("{name} every header"),
            (
                recorded_response(case).0,
                python_preflight_headers(case),
                recorded_response(case).2,
            ),
        ));
        relayed.push((format!("{name} native"), (Answer::default(), received)));
        relayed_expected.push((format!("{name} native"), (Answer::default(), Vec::new())));
        let without = send(&unmounted, &seen, &probe).await;
        relayed.push((format!("{name} proxy"), send(&proxy, &seen, &probe).await));
        relayed_expected.push((format!("{name} proxy"), without));
    }
    assert_eq!(
        mismatches(&observed, &expected, |answer| format!("{answer:?}")),
        Vec::<String>::new(),
        "the native preflight is Python's recorded answer"
    );
    assert_eq!(
        mismatches(&relayed, &relayed_expected, brief),
        Vec::<String>::new(),
        "nothing reaches Python on the native mount, and Proxy relays as no mount"
    );
}

/// The user that owns [`class_a_database`]'s class A session.
pub(crate) const CLASS_A_USER: &str = "41000000-0000-4000-8000-000000000001";

/// A run database with the schema, one user and a live class A session for `token`, or
/// `None` after printing a skip line when no test hub is configured.
pub(crate) fn class_a_database(token: &str) -> RunDatabase {
    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let user = CLASS_A_USER;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'mount@example.test', 'Fixture', 'fixture')",
            &[&user],
        )
        .expect("insert the user");
    client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
            &[&user, &token_hash(token)],
        )
        .expect("insert the session row");
    run
}

/// A class A cookie is adjudicated by the front door like an API key: above 4 MiB it gets
/// the SDK's 413 on every method, declared or streamed, and below the cap every landed case
/// relays as the fallback relays it, from a remote peer as well as from this host.
#[test]
fn a_class_a_cookie_gets_413_above_4_mib_and_relays_every_case_below_it() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-fixture-".repeat(4);
    let token = token.as_str();
    let run = class_a_database(token);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-mount-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let (backend, seen) = stub_backend().await;
        let signing = signing_home();
        let configure = |state: FrontDoorState| state.with_session_cookies(Arc::clone(&verifier));
        let unmounted = door(Mount::Unmounted, configure(base_state(backend, &signing)));
        let native = door(Mount::Native, configure(base_state(backend, &signing)));
        let cookie = format!("gobby_session={token}");
        let pairs = [("cookie", cookie.as_str())];
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for (name, call) in landed_cases() {
            for peer in [PEER, REMOTE_PEER] {
                for (step, probe) in session_probes(&pairs, &call).into_iter().enumerate() {
                    let probe = probe.with_peer(peer);
                    let label = format!("{name} from {peer} step {step}");
                    let without = send(&unmounted, &seen, &probe).await;
                    observed.push((label.clone(), send(&native, &seen, &probe).await));
                    expected.push((label, without));
                }
            }
        }
        for (label, probe) in oversize_rows(&pairs) {
            let (answer, received) = send(&native, &seen, &probe).await;
            observed.push((label.clone(), (answer.literal(), received)));
            expected.push((label, (too_large(), Vec::new())));
        }
        assert_eq!(
            mismatches(&observed, &expected, brief),
            Vec::<String>::new()
        );
    });
}
