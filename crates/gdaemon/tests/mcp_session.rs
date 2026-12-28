//! The gateway's `/mcp` session table.
//!
//! An entry comes only from a relayed `initialize` from an API key or a class A cookie
//! whose correlated JSON-RPC result was seen, and it carries the owner key of the
//! credential that opened it. It is dropped on a confirmed DELETE, any relayed 404 for its
//! session, any backend status publish and idle expiry, and it survives a DELETE Python
//! rejected or one whose outcome is unknown. Before a native effect the probe sends one
//! `ping` on the current credentials, and only the correlated `ping` result yields a
//! ticket that the check and commit fences accept.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use bytes::Bytes;
use futures_util::stream;
use gobby_core::admission::{
    Admission, Caller, Confinement, InternalCall, InternalCallError, OutboundRequest,
};
use gobby_core::api_key_format;
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions as ContextExtensions, FamilyContext,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SessionCookieVerifier, token_hash,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::{
    DeleteAnswer, EffectBarrier, EntryState, OwnerKey, PROBE_ID_PREFIX, PendingInitialize,
    ProbeOutcome, SessionTable, Settlement, Stale, Ticket, session_not_found,
};
use gobby_daemon::mcp::surface::{GatewayMount, McpTransport};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use crate::mcp_mount::{CLASS_A_USER, class_a_database};
use crate::mcp_runtime::{ContextHandles, no_node_name};

#[path = "mcp_session/native_transport.rs"]
mod native_transport;

/// The session id every fixture entry and the stub backend's `initialize` use.
const SESSION: &str = "stub-session-1";

/// A second session id for a control entry beside [`SESSION`].
const OTHER_SESSION: &str = "stub-session-2";

const PROTOCOL: &str = "2025-06-18";

const ORIGIN: &str = "http://localhost:5173";

const HOST: &str = "127.0.0.1:60887";

const PEER: &str = "127.0.0.1:4000";

const BREAK_GLASS: &str = "fixture-break-glass-credential";

/// A class B cookie value: the class B prefix and a fixture token.
fn class_b_token() -> String {
    format!("{BROWSER_COOKIE_PREFIX}fixture.token")
}

/// A `Cookie` header value carrying [`class_b_token`].
fn class_b_cookie() -> String {
    format!("gobby_session={}", class_b_token())
}

/// The backend status every fixture table starts from.
fn starting() -> BackendStatus {
    BackendStatus::Starting { pid: 100 }
}

fn key_identity(key_id: &str) -> KeyIdentity {
    KeyIdentity {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: key_id.into(),
    }
}

fn api_key_owner(key_id: &str) -> OwnerKey {
    OwnerKey::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: key_id.into(),
    }
}

/// Extensions as the front door leaves them on a request it admitted with `caller` and
/// verified `credential` on.
fn admitted(admission: Admission, credential: Option<VerifiedCredential>) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(admission);
    if let Some(credential) = credential {
        extensions.insert(credential);
    }
    extensions
}

fn api_key_extensions(key_id: &str) -> Extensions {
    let identity = key_identity(key_id);
    admitted(
        Admission::Admitted(Caller::ApiKey {
            user_id: identity.user_id.clone(),
            machine_id: identity.machine_id.clone(),
            key_id: identity.key_id.clone(),
        }),
        Some(VerifiedCredential::ApiKey(identity)),
    )
}

fn browser_extensions(token: &str) -> Extensions {
    admitted(
        Admission::Admitted(Caller::Browser {
            user_id: "user-1".into(),
        }),
        Some(VerifiedCredential::BrowserCookie(token.into())),
    )
}

/// The head of a request carrying `extensions`.
fn parts_with(extensions: Extensions) -> Parts {
    let (mut parts, ()) = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .body(())
        .expect("a request head")
        .into_parts();
    parts.extensions = extensions;
    parts
}

/// How the fake backend answers a probe's `ping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reply {
    /// The correlated result, as JSON.
    Result,
    /// The correlated result, as an SSE event.
    ResultSse,
    /// A JSON-RPC error inside a 200.
    Error,
    /// A JSON-RPC error inside a 200, as an SSE event.
    ErrorSse,
    /// The correlated response carrying an error member beside its result, as JSON.
    ResultAndError,
    /// The correlated response carrying an error member beside its result, as an SSE event.
    ResultAndErrorSse,
    /// The SDK's 404 for an unknown session.
    NotFound,
    /// A 500.
    ServerError,
    /// A result for another id.
    OtherId,
    /// An SSE event cut off before its message ends.
    Truncated,
    /// More than the probe's read bound before the correlated result.
    Oversize,
    /// The correlated result, six seconds late.
    Slow,
    /// No connection.
    Transport,
}

/// What the fake backend received for one probe.
#[derive(Clone, Debug, PartialEq)]
struct Sent {
    credential: Option<VerifiedCredential>,
    method: Method,
    path: String,
    query: Option<String>,
    session: Option<String>,
    accept: Option<String>,
    content_type: Option<String>,
    body: Value,
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// An internal caller that answers every probe with one scripted [`Reply`] and records
/// what it was sent.
struct FakeInternal {
    reply: Mutex<Reply>,
    sent: Mutex<Vec<Sent>>,
}

impl FakeInternal {
    fn new(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            reply: Mutex::new(reply),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn set(&self, reply: Reply) {
        *self.reply.lock().expect("reply") = reply;
    }

    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().expect("sent").clone()
    }
}

fn json_response(status: u16, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a response")
}

fn sse_response(text: String) -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(text))
        .expect("a response")
}

fn not_found_body() -> Value {
    json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Session not found"}})
}

impl InternalCall for FakeInternal {
    fn forward<'a>(
        &'a self,
        inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let OutboundRequest {
                method,
                path,
                query,
                headers,
                body,
            } = outbound;
            let bytes = body
                .collect()
                .await
                .map(|b| b.to_bytes())
                .unwrap_or_default();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            self.sent.lock().expect("sent").push(Sent {
                credential: inbound.extensions.get::<VerifiedCredential>().cloned(),
                method,
                path,
                query,
                session: header_text(&headers, "mcp-session-id"),
                accept: header_text(&headers, "accept"),
                content_type: header_text(&headers, "content-type"),
                body,
            });
            let result = json!({"jsonrpc": "2.0", "id": id, "result": {}});
            let error =
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}});
            let both = json!({"jsonrpc": "2.0", "id": id, "result": {}, "error": {"code": -32603, "message": "boom"}});
            let reply = *self.reply.lock().expect("reply");
            Ok(match reply {
                Reply::Result => json_response(200, &result),
                Reply::ResultSse => sse_response(format!("event: message\ndata: {result}\n\n")),
                Reply::Error => json_response(200, &error),
                Reply::ErrorSse => sse_response(format!("event: message\ndata: {error}\n\n")),
                Reply::ResultAndError => json_response(200, &both),
                Reply::ResultAndErrorSse => {
                    sse_response(format!("event: message\ndata: {both}\n\n"))
                }
                Reply::NotFound => json_response(404, &not_found_body()),
                Reply::ServerError => Response::builder()
                    .status(500)
                    .body(Body::from("Internal Server Error"))
                    .expect("a response"),
                Reply::OtherId => json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": "another-id", "result": {}}),
                ),
                Reply::Truncated => {
                    let text = format!("event: message\ndata: {result}");
                    sse_response(text[..text.len() - 4].to_owned())
                }
                Reply::Oversize => sse_response(format!(
                    ": {}\n\nevent: message\ndata: {result}\n\n",
                    "x".repeat(17 * 1024)
                )),
                Reply::Slow => {
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    json_response(200, &result)
                }
                Reply::Transport => return Err(InternalCallError::Unavailable),
            })
        })
    }
}

/// Runs a closure once, in the gap between probe and commit.
#[derive(Default)]
struct Gap {
    action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    runs: Mutex<usize>,
}

impl Gap {
    fn arm(&self, action: impl FnOnce() + Send + 'static) {
        *self.action.lock().expect("gap") = Some(Box::new(action));
    }

    fn runs(&self) -> usize {
        *self.runs.lock().expect("gap runs")
    }
}

impl EffectBarrier for Gap {
    fn between<'a>(&'a self, _ticket: &'a Ticket) -> BoxFut<'a, ()> {
        Box::pin(async move {
            *self.runs.lock().expect("gap runs") += 1;
            let action = self.action.lock().expect("gap").take();
            if let Some(action) = action {
                action();
            }
        })
    }
}

/// One table over its own backend status channel and fake internal caller, built by the
/// native runtime start of a context holding both.
struct Fixture {
    table: Arc<SessionTable>,
    backend: watch::Sender<BackendStatus>,
    internal: Arc<FakeInternal>,
    gap: Arc<Gap>,
    _context: FamilyContext,
}

/// The session table of a context's native runtime: the context holds the runtime, and the
/// runtime holds the table.
fn sessions_of(context: &FamilyContext) -> Arc<SessionTable> {
    let table = context
        .extension::<NativeRuntime>()
        .and_then(|runtime| runtime.sessions().cloned());
    assert!(table.is_some(), "the native runtime holds a session table");
    table.unwrap_or_else(|| unreachable!("asserted above"))
}

async fn fixture(reply: Reply) -> Fixture {
    let (backend, receiver) = watch::channel(starting());
    let internal = FakeInternal::new(reply);
    let gap = Arc::new(Gap::default());
    let mut extensions = ContextExtensions::new();
    extensions.insert(Arc::clone(&internal) as Arc<dyn InternalCall>);
    extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
    let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
        .install(extensions, GatewayMount::Native, no_node_name())
        .await;
    Fixture {
        table: sessions_of(&context),
        backend,
        internal,
        gap,
        _context: context,
    }
}

/// Publishes an entry for `session` owned by `owner` from a snapshot of an unchanged
/// backend: its incarnation, or `None` when no entry was created. Each test folds the
/// result into its own final assertion.
fn open(table: &SessionTable, session: &str, owner: OwnerKey) -> Option<u64> {
    let snapshot = table.snapshot();
    table.admit(session, owner, &snapshot)
}

/// Probes `session` on key-1's credentials: the ticket when the probe proceeded, or
/// `None`. Each test folds the result into its own final assertion.
async fn ticket(table: &SessionTable, session: &str) -> Option<Ticket> {
    let outcome = table
        .probe(&parts_with(api_key_extensions("key-1")), session)
        .await;
    match outcome {
        ProbeOutcome::Proceed(ticket) => Some(ticket),
        ProbeOutcome::Gone | ProbeOutcome::Relay => None,
    }
}

/// The check on `ticket`, or `None` when there is no ticket.
fn check(table: &SessionTable, ticket: Option<&Ticket>) -> Option<Result<(), Stale>> {
    ticket.map(|ticket| table.check(ticket))
}

/// The commit on `ticket` with its guard released at once, or `None` when there is no
/// ticket.
fn commit(table: &SessionTable, ticket: Option<&Ticket>) -> Option<Result<(), Stale>> {
    ticket.map(|ticket| table.commit(ticket).map(drop))
}

fn outcome_name(outcome: &ProbeOutcome) -> &'static str {
    match outcome {
        ProbeOutcome::Proceed(_) => "proceed",
        ProbeOutcome::Gone => "gone",
        ProbeOutcome::Relay => "relay",
    }
}

fn state_of(table: &SessionTable, session: &str) -> Option<(EntryState, u64)> {
    table
        .entry(session)
        .map(|entry| (entry.state, entry.state_version))
}

/// An owner key is bound to the credential: two API keys of one user, or two cookie
/// sessions of one user, have different keys. Only an API key and a class A cookie have
/// one.
#[test]
fn owner_keys_bind_the_credential_not_the_user() {
    let confined = Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "user-1".into(),
        project_id: "4b000000-0000-4000-8000-000000000001".into(),
        session_id: None,
        run_id: Some("run-1".into()),
        expires_at: 4_000_000_000,
    }));
    let cases = [
        ("api key 1", api_key_extensions("key-1")),
        ("api key 2", api_key_extensions("key-2")),
        ("cookie a", browser_extensions("token-a")),
        ("cookie b", browser_extensions("token-b")),
        (
            "break-glass",
            admitted(Admission::Admitted(Caller::BreakGlass), None),
        ),
        (
            "class B cookie",
            admitted(
                confined,
                Some(VerifiedCredential::BrowserConfinedCookie(class_b_token())),
            ),
        ),
        (
            "unauthenticated",
            admitted(Admission::Unauthenticated, None),
        ),
        ("no admission", Extensions::new()),
    ];
    let observed: Vec<_> = cases
        .iter()
        .map(|(label, extensions)| (*label, OwnerKey::of(extensions)))
        .collect();
    let expected = vec![
        ("api key 1", Some(api_key_owner("key-1"))),
        ("api key 2", Some(api_key_owner("key-2"))),
        ("cookie a", Some(browser_owner("token-a"))),
        ("cookie b", Some(browser_owner("token-b"))),
        ("break-glass", None),
        ("class B cookie", None),
        ("unauthenticated", None),
        ("no admission", None),
    ];
    assert_eq!(observed, expected);
}

/// A DELETE answered 200 or 404 terminated the session; every other 4xx, 401 included,
/// was refused before the session was touched; anything else leaves it unknown.
#[test]
fn a_delete_answer_settles_as_confirmed_rejected_or_ambiguous() {
    let statuses = [
        200, 404, 400, 401, 403, 405, 406, 413, 415, 421, 204, 302, 500, 503,
    ];
    let mut observed: Vec<_> = statuses
        .iter()
        .map(|status| {
            let answer = DeleteAnswer::Status(StatusCode::from_u16(*status).expect("a status"));
            (status.to_string(), answer.settlement())
        })
        .collect();
    observed.push(("failed".into(), DeleteAnswer::Failed.settlement()));
    let mut expected: Vec<_> = statuses
        .iter()
        .map(|status| {
            let settlement = match status {
                200 | 404 => Settlement::Confirmed,
                400..=499 => Settlement::Rejected,
                _ => Settlement::Ambiguous,
            };
            (status.to_string(), settlement)
        })
        .collect();
    expected.push(("failed".into(), Settlement::Ambiguous));
    assert_eq!(observed, expected);
}

/// A commit that fails after the policy pass answers exactly as the SDK does for a dead
/// session.
#[tokio::test]
async fn a_stale_commit_answers_the_sdks_session_not_found() {
    let response = session_not_found();
    let status = response.status().as_u16();
    let content_type = header_text(response.headers(), "content-type");
    let body = response
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    assert_eq!(
        (
            status,
            content_type,
            String::from_utf8_lossy(&body).into_owned()
        ),
        (
            404,
            Some("application/json".to_owned()),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Session not found"}}"#
                .to_owned()
        )
    );
}

fn initialize_result(id: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": PROTOCOL, "capabilities": {}, "serverInfo": {"name": "stub", "version": "1"}}})
}

/// An `initialize` answer as the tee sees it.
struct Handshake {
    content_type: &'static str,
    session_header: bool,
    chunks: Vec<Result<Bytes, std::io::Error>>,
}

impl Handshake {
    fn json(message: &Value) -> Self {
        Self {
            content_type: "application/json",
            session_header: true,
            chunks: vec![Ok(Bytes::from(message.to_string()))],
        }
    }

    fn sse(text: String) -> Self {
        Self {
            content_type: "text/event-stream",
            session_header: true,
            chunks: vec![Ok(Bytes::from(text))],
        }
    }

    fn response(self) -> Response<Body> {
        let mut builder = Response::builder()
            .status(200)
            .header("content-type", self.content_type);
        if self.session_header {
            builder = builder.header("mcp-session-id", SESSION);
        }
        builder
            .body(Body::from_stream(stream::iter(self.chunks)))
            .expect("a response")
    }

    fn bytes(&self) -> Option<(usize, u64)> {
        let mut bytes = Vec::new();
        for chunk in &self.chunks {
            bytes.extend_from_slice(chunk.as_ref().ok()?);
        }
        Some(fingerprint(&bytes))
    }
}

/// A body's length and FNV-1a digest, enough to tell two bodies apart without printing
/// either.
fn fingerprint(bytes: &[u8]) -> (usize, u64) {
    let digest = bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (bytes.len(), digest)
}

/// Sends `handshake`, an answer to an `initialize` from `owner`, through a fresh table's
/// tee and reads it whole: the owner of the entry it created, if any, and the fingerprint
/// of what the client got (`None` when the stream broke).
async fn tee(handshake: Handshake, owner: OwnerKey) -> (Option<OwnerKey>, Option<(usize, u64)>) {
    let fx = fixture(Reply::Result).await;
    let pending = PendingInitialize {
        request_id: json!(1),
        owner,
        snapshot: fx.table.snapshot(),
    };
    let response = fx.table.tee_initialize(pending, handshake.response());
    let read = response
        .into_body()
        .collect()
        .await
        .ok()
        .map(|body| fingerprint(&body.to_bytes()));
    (fx.table.entry(SESSION).map(|entry| entry.owner), read)
}

/// The owner key of the class A cookie session for `token`.
fn browser_owner(token: &str) -> OwnerKey {
    OwnerKey::Browser {
        user_id: "user-1".into(),
        cookie_session: token_hash(token),
    }
}

/// The tee creates an entry, owned by the API key or class A cookie that sent the
/// `initialize`, only from the JSON-RPC response whose id matches it, carrying a result
/// with a protocol version, seen within 64 KiB, and the client gets the answer unchanged
/// either way.
#[tokio::test]
async fn only_a_correlated_initialize_result_creates_an_entry() {
    let ok = initialize_result(&json!(1));
    let ok_sse = format!(
        "event: message\ndata: {}\n\nevent: message\ndata: {ok}\n\n",
        json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}})
    );
    let mut no_header = Handshake::json(&ok);
    no_header.session_header = false;
    let cut = format!("event: message\ndata: {ok}");
    let truncated = Handshake::sse(cut[..cut.len() - 10].to_owned());
    let broken = Handshake {
        content_type: "text/event-stream",
        session_header: true,
        chunks: vec![
            Ok(Bytes::from_static(b"event: message\ndata: {\"jsonrpc\"")),
            Err(std::io::Error::other("the backend went away")),
        ],
    };
    let preamble = format!(
        ": {}\n\nevent: message\ndata: {ok}\n\n",
        "x".repeat(64 * 1024)
    );
    let class_a_ok_sse = format!("event: message\ndata: {ok}\n\n");
    let api_key = api_key_owner("key-1");
    let class_a = browser_owner("token-a");
    let error = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "bad"}});
    let cases = [
        ("json result", &api_key, Handshake::json(&ok), true),
        (
            "sse result after a notification",
            &api_key,
            Handshake::sse(ok_sse),
            true,
        ),
        (
            "json result, class A cookie",
            &class_a,
            Handshake::json(&ok),
            true,
        ),
        (
            "sse result, class A cookie",
            &class_a,
            Handshake::sse(class_a_ok_sse),
            true,
        ),
        (
            "error member, class A cookie",
            &class_a,
            Handshake::json(&error),
            false,
        ),
        ("error member", &api_key, Handshake::json(&error), false),
        (
            "mismatched id",
            &api_key,
            Handshake::json(&initialize_result(&json!(2))),
            false,
        ),
        (
            "result without a protocol version",
            &api_key,
            Handshake::json(&json!({"jsonrpc": "2.0", "id": 1, "result": {}})),
            false,
        ),
        ("no session id", &api_key, no_header, false),
        ("ended before the result", &api_key, truncated, false),
        ("broken before the result", &api_key, broken, false),
        (
            "more than 64 KiB first",
            &api_key,
            Handshake::sse(preamble),
            false,
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, owner, handshake, creates) in cases {
        let sent = handshake.bytes();
        let (created, read) = tee(handshake, owner.clone()).await;
        observed.push((label, created, read));
        expected.push((label, creates.then(|| owner.clone()), sent));
    }
    assert_eq!(observed, expected);
}

/// An `initialize` answer whose correlated response carries an error member beside a
/// result with a protocol version is a failed handshake: it creates no entry, as JSON or as
/// an SSE event, for an API key or a class A cookie, and the client gets it unchanged. The
/// same answer without the error member creates one.
#[tokio::test]
async fn an_initialize_answer_carrying_an_error_member_beside_its_result_creates_no_entry() {
    let ok = initialize_result(&json!(1));
    let mut both = ok.clone();
    if let Some(message) = both.as_object_mut() {
        message.insert(
            "error".into(),
            json!({"code": -32603, "message": "initialize failed"}),
        );
    }
    let api_key = api_key_owner("key-1");
    let class_a = browser_owner("token-a");
    let cases = [
        ("result alone, json", &api_key, Handshake::json(&ok), true),
        (
            "result and error, json",
            &api_key,
            Handshake::json(&both),
            false,
        ),
        (
            "result and error, sse",
            &api_key,
            Handshake::sse(format!("event: message\ndata: {both}\n\n")),
            false,
        ),
        (
            "result and error, json, class A cookie",
            &class_a,
            Handshake::json(&both),
            false,
        ),
        (
            "result and error, sse, class A cookie",
            &class_a,
            Handshake::sse(format!("event: message\ndata: {both}\n\n")),
            false,
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, owner, handshake, creates) in cases {
        let sent = handshake.bytes();
        let (created, read) = tee(handshake, owner.clone()).await;
        observed.push((label, created, read));
        expected.push((label, creates.then(|| owner.clone()), sent));
    }
    assert_eq!(observed, expected);
}

/// A client that stops reading before the result creates nothing; one that reads the same
/// answer whole does.
#[tokio::test]
async fn a_client_disconnect_before_the_initialize_result_creates_no_entry() {
    let fx = fixture(Reply::Result).await;
    let answer = |session: &'static str| {
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .header("mcp-session-id", session)
            .body(Body::from(initialize_result(&json!(1)).to_string()))
            .expect("a response")
    };
    let pending = || PendingInitialize {
        request_id: json!(1),
        owner: api_key_owner("key-1"),
        snapshot: fx.table.snapshot(),
    };
    let read = fx.table.tee_initialize(pending(), answer(SESSION));
    let _ = read.into_body().collect().await;
    let dropped = fx.table.tee_initialize(pending(), answer(OTHER_SESSION));
    drop(dropped);
    assert_eq!(
        (
            fx.table.entry(SESSION).is_some(),
            fx.table.entry(OTHER_SESSION).is_some()
        ),
        (true, false)
    );
}

/// A backend publish after the snapshot and before the result is seen creates no entry.
#[tokio::test]
async fn a_publish_during_the_relayed_initialize_creates_no_entry() {
    let fx = fixture(Reply::Result).await;
    let quiet = fx.table.snapshot();
    let created_quiet = fx
        .table
        .admit(SESSION, api_key_owner("key-1"), &quiet)
        .is_some();
    let raced = fx.table.snapshot();
    fx.backend
        .send(BackendStatus::Starting { pid: 101 })
        .expect("publish");
    let created_raced = fx
        .table
        .admit(OTHER_SESSION, api_key_owner("key-1"), &raced)
        .is_some();
    assert_eq!((created_quiet, created_raced), (true, false));
}

/// The probe sends one `ping` in the session, on the current request's credentials, with
/// a gateway id; a session with no entry is not probed.
#[tokio::test]
async fn the_probe_sends_one_ping_in_the_session_on_the_current_credentials() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let current = parts_with(api_key_extensions("key-1"));
    let outcome = fx.table.probe(&current, SESSION).await;
    let unknown = fx.table.probe(&current, OTHER_SESSION).await;
    let sent = fx.internal.sent();
    let ids: Vec<bool> = sent
        .iter()
        .map(|sent| {
            sent.body
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with(PROBE_ID_PREFIX))
        })
        .collect();
    let shapes: Vec<_> = sent
        .iter()
        .map(|sent| {
            (
                sent.credential.clone(),
                sent.method.clone(),
                sent.path.clone(),
                sent.query.clone(),
                sent.session.clone(),
                sent.accept.clone(),
                sent.content_type.clone(),
                sent.body.get("method").cloned(),
                sent.body.get("jsonrpc").cloned(),
            )
        })
        .collect();
    assert_eq!(
        (
            opened,
            outcome_name(&outcome),
            outcome_name(&unknown),
            ids,
            shapes
        ),
        (
            true,
            "proceed",
            "relay",
            vec![true],
            vec![(
                Some(VerifiedCredential::ApiKey(key_identity("key-1"))),
                Method::POST,
                "/mcp".to_owned(),
                None,
                Some(SESSION.to_owned()),
                Some("application/json, text/event-stream".to_owned()),
                Some("application/json".to_owned()),
                Some(json!("ping")),
                Some(json!("2.0")),
            )]
        )
    );
}

/// Only the correlated `ping` result proceeds. A 404 drops the entry; a JSON-RPC error, a
/// 500, another id, a truncated or oversize reply, a slow reply and a transport error each
/// relay and keep the entry. Each case sends exactly one `ping`.
#[tokio::test(start_paused = true)]
async fn the_probe_passes_only_on_a_correlated_ping_result() {
    let cases = [
        (Reply::Result, "proceed", true),
        (Reply::ResultSse, "proceed", true),
        (Reply::NotFound, "gone", false),
        (Reply::Error, "relay", true),
        (Reply::ServerError, "relay", true),
        (Reply::OtherId, "relay", true),
        (Reply::Truncated, "relay", true),
        (Reply::Oversize, "relay", true),
        (Reply::Slow, "relay", true),
        (Reply::Transport, "relay", true),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (reply, outcome, kept) in cases {
        let fx = fixture(reply).await;
        let created = fx
            .table
            .admit(SESSION, api_key_owner("key-1"), &fx.table.snapshot())
            .is_some();
        let got = fx
            .table
            .probe(&parts_with(api_key_extensions("key-1")), SESSION)
            .await;
        observed.push((
            reply,
            created,
            outcome_name(&got),
            fx.table.entry(SESSION).is_some(),
            fx.internal.sent().len(),
        ));
        expected.push((reply, true, outcome, kept, 1));
    }
    assert_eq!(observed, expected);
}

/// A `ping` answer whose correlated response carries an error member relays and keeps the
/// entry whether or not it also carries a result, as JSON or as an SSE event; only the
/// result alone proceeds. Each case sends exactly one `ping`.
#[tokio::test]
async fn a_ping_answer_carrying_an_error_member_relays_even_beside_a_result() {
    let cases = [
        (Reply::Result, "proceed"),
        (Reply::Error, "relay"),
        (Reply::ErrorSse, "relay"),
        (Reply::ResultAndError, "relay"),
        (Reply::ResultAndErrorSse, "relay"),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (reply, outcome) in cases {
        let fx = fixture(reply).await;
        let created = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
        let got = fx
            .table
            .probe(&parts_with(api_key_extensions("key-1")), SESSION)
            .await;
        observed.push((
            reply,
            created,
            outcome_name(&got),
            fx.table.entry(SESSION).is_some(),
            fx.internal.sent().len(),
        ));
        expected.push((reply, true, outcome, true, 1));
    }
    assert_eq!(observed, expected);
}

/// A proceeding probe's ticket passes the check and the commit, and the commit holds the
/// entry in flight until its guard drops.
#[tokio::test]
async fn a_proceeding_probe_yields_a_ticket_that_checks_and_commits() {
    let fx = fixture(Reply::Result).await;
    let incarnation = open(&fx.table, SESSION, api_key_owner("key-1"));
    let ticket = ticket(&fx.table, SESSION).await;
    let checked = check(&fx.table, ticket.as_ref());
    let guard = ticket.as_ref().map(|ticket| fx.table.commit(ticket));
    let committed = guard.as_ref().map(Result::is_ok);
    let held = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    drop(guard);
    let released = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    assert_eq!(
        (
            incarnation.is_some(),
            ticket
                .as_ref()
                .map(|ticket| (ticket.session_id().to_owned(), ticket.incarnation())),
            checked,
            committed,
            held,
            released
        ),
        (
            true,
            incarnation.map(|incarnation| (SESSION.to_owned(), incarnation)),
            Some(Ok(())),
            Some(true),
            Some(1),
            Some(0)
        )
    );
}

/// With the cleanup task parked, a DELETE, a replacement publish, or two publishes that
/// coalesce back to the original value in the gap between probe and commit each make the
/// commit stale once; with nothing in the gap it commits.
#[tokio::test]
async fn anything_in_the_gap_between_probe_and_commit_makes_the_commit_stale() {
    let mut observed = Vec::new();
    for gap in ["nothing", "delete", "replacement", "coalesced pair"] {
        let fx = fixture(Reply::Result).await;
        let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
        let ticket = ticket(&fx.table, SESSION).await;
        let table = Arc::clone(&fx.table);
        let backend = fx.backend.clone();
        match gap {
            "delete" => fx.gap.arm(move || {
                let _ = table.begin_delete(SESSION, &api_key_owner("key-1"));
            }),
            "replacement" => fx.gap.arm(move || {
                let _ = backend.send(BackendStatus::Starting { pid: 101 });
            }),
            "coalesced pair" => fx.gap.arm(move || {
                let _ = backend.send(BackendStatus::Stopped);
                let _ = backend.send(starting());
            }),
            _ => {}
        }
        let committed = match &ticket {
            Some(ticket) => Some(fx.table.fence(ticket).await.map(drop)),
            None => None,
        };
        observed.push((gap, opened, committed, fx.gap.runs()));
    }
    assert_eq!(
        observed,
        vec![
            ("nothing", true, Some(Ok(())), 1),
            ("delete", true, Some(Err(Stale)), 1),
            ("replacement", true, Some(Err(Stale)), 1),
            ("coalesced pair", true, Some(Err(Stale)), 1),
        ]
    );
}

/// A publish between the probe and the policy pass fails the check, so the request
/// relays before the policy runs.
#[tokio::test]
async fn a_failed_check_before_the_policy_pass_relays() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let ticket = ticket(&fx.table, SESSION).await;
    let before = check(&fx.table, ticket.as_ref());
    fx.backend
        .send(BackendStatus::Starting { pid: 101 })
        .expect("publish");
    let after = check(&fx.table, ticket.as_ref());
    assert_eq!(
        (opened, before, after),
        (true, Some(Ok(())), Some(Err(Stale)))
    );
}

/// A commit taken before a DELETE is marked runs to completion; the DELETE then removes
/// the entry on its confirmation.
#[tokio::test]
async fn a_commit_taken_before_a_delete_runs_to_completion() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let ticket = ticket(&fx.table, SESSION).await;
    let guard = ticket.as_ref().map(|ticket| fx.table.commit(ticket));
    let committed = guard.as_ref().is_some_and(Result::is_ok);
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    let in_flight = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    drop(guard);
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::OK));
    }
    assert_eq!(
        (
            opened,
            committed,
            token.is_some(),
            in_flight,
            fx.table.entry(SESSION).is_some()
        ),
        (true, true, true, Some(1), false)
    );
}

/// While a DELETE is unsettled the entry is not served and the check and commit are
/// stale. A rejection reopens it with a new state version, so the old ticket stays stale
/// and a fresh probe's ticket passes.
#[tokio::test]
async fn check_and_commit_are_stale_while_a_delete_is_unsettled() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let old = ticket(&fx.table, SESSION).await;
    let owner = api_key_owner("key-1");
    let token = fx.table.begin_delete(SESSION, &owner);
    let closing = (
        state_of(&fx.table, SESSION).map(|(state, _)| state),
        fx.table.serves(SESSION, &owner),
        check(&fx.table, old.as_ref()),
        commit(&fx.table, old.as_ref()),
    );
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::FORBIDDEN));
    }
    let reopened = (
        fx.table.serves(SESSION, &owner),
        check(&fx.table, old.as_ref()),
        commit(&fx.table, old.as_ref()),
    );
    let fresh = ticket(&fx.table, SESSION).await;
    assert_eq!(
        (
            (opened, token.is_some()),
            closing,
            reopened,
            check(&fx.table, fresh.as_ref())
        ),
        (
            (true, true),
            (
                token.map(|token| EntryState::Closing { token }),
                false,
                Some(Err(Stale)),
                Some(Err(Stale))
            ),
            (true, Some(Err(Stale)), Some(Err(Stale))),
            Some(Ok(()))
        )
    );
}

/// A DELETE Python refused (a bad Origin's 403) keeps the session; the next call's probe
/// passes and it commits once.
#[tokio::test]
async fn a_rejected_delete_keeps_the_session_for_the_next_native_call() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::FORBIDDEN));
    }
    let state = state_of(&fx.table, SESSION).map(|(state, _)| state);
    let ticket = ticket(&fx.table, SESSION).await;
    let committed = commit(&fx.table, ticket.as_ref());
    assert_eq!(
        (opened, token.is_some(), state, committed),
        (true, true, Some(EntryState::Open), Some(Ok(())))
    );
}

/// A DELETE whose outcome is unknown (a transport error) reopens the entry; the next
/// probe's 404 then drops it and relays.
#[tokio::test]
async fn an_ambiguous_delete_reopens_until_a_probe_meets_404() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    if let Some(token) = token {
        fx.table.settle_delete(token, DeleteAnswer::Failed);
    }
    let reopened = state_of(&fx.table, SESSION).map(|(state, _)| state);
    fx.internal.set(Reply::NotFound);
    let outcome = fx
        .table
        .probe(&parts_with(api_key_extensions("key-1")), SESSION)
        .await;
    assert_eq!(
        (
            opened,
            token.is_some(),
            reopened,
            outcome_name(&outcome),
            fx.table.entry(SESSION).is_some()
        ),
        (true, true, Some(EntryState::Open), "gone", false)
    );
}

/// After an ambiguous DELETE a successful probe issues a fresh ticket, which commits;
/// a ticket from before the DELETE stays stale.
#[tokio::test]
async fn after_an_ambiguous_delete_a_fresh_probe_revalidates() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let old = ticket(&fx.table, SESSION).await;
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    if let Some(token) = token {
        fx.table.settle_delete(token, DeleteAnswer::Failed);
    }
    let fresh = ticket(&fx.table, SESSION).await;
    let moved_on = old
        .as_ref()
        .zip(fresh.as_ref())
        .map(|(old, fresh)| fresh.state_version() > old.state_version());
    assert_eq!(
        (
            (opened, token.is_some()),
            commit(&fx.table, old.as_ref()),
            commit(&fx.table, fresh.as_ref()),
            moved_on
        ),
        ((true, true), Some(Err(Stale)), Some(Ok(())), Some(true))
    );
}

/// A 401 settles as a rejection and a 204 as unknown: each reopens the entry and moves its
/// state version twice (to Closing and back).
#[tokio::test]
async fn a_401_and_a_204_to_a_tracked_delete_reopen_the_entry() {
    let mut observed = Vec::new();
    for status in [StatusCode::UNAUTHORIZED, StatusCode::NO_CONTENT] {
        let fx = fixture(Reply::Result).await;
        let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
        let before = state_of(&fx.table, SESSION).map(|(_, version)| version);
        let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
        if let Some(token) = token {
            fx.table.settle_delete(token, DeleteAnswer::Status(status));
        }
        let after = state_of(&fx.table, SESSION);
        observed.push((
            status.as_u16(),
            (opened, token.is_some()),
            after.map(|(state, _)| state),
            after.zip(before).map(|((_, after), before)| after - before),
        ));
    }
    assert_eq!(
        observed,
        vec![
            (401, (true, true), Some(EntryState::Open), Some(2)),
            (204, (true, true), Some(EntryState::Open), Some(2)),
        ]
    );
}

/// Two overlapping DELETEs, the first rejected and the second confirmed, leave the entry
/// gone in either settlement order; the rejection never reopens a newer DELETE's mark.
#[tokio::test]
async fn overlapping_deletes_end_with_the_entry_gone_in_either_order() {
    let rejected = DeleteAnswer::Status(StatusCode::FORBIDDEN);
    let confirmed = DeleteAnswer::Status(StatusCode::OK);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for rejection_first in [true, false] {
        let fx = fixture(Reply::Result).await;
        let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
        let owner = api_key_owner("key-1");
        let first = fx.table.begin_delete(SESSION, &owner);
        let second = fx.table.begin_delete(SESSION, &owner);
        let mut between = None;
        if let (Some(first), Some(second)) = (first, second) {
            if rejection_first {
                fx.table.settle_delete(first, rejected);
                between = state_of(&fx.table, SESSION).map(|(state, _)| state);
                fx.table.settle_delete(second, confirmed);
            } else {
                fx.table.settle_delete(second, confirmed);
                between = state_of(&fx.table, SESSION).map(|(state, _)| state);
                fx.table.settle_delete(first, rejected);
            }
        }
        observed.push((
            rejection_first,
            (opened, first.is_some(), second.is_some(), first != second),
            between,
            fx.table.entry(SESSION).is_some(),
        ));
        // The rejection settled first leaves the newer DELETE's mark in place.
        let mark = second
            .filter(|_| rejection_first)
            .map(|token| EntryState::Closing { token });
        expected.push((rejection_first, (true, true, true, true), mark, false));
    }
    assert_eq!(observed, expected);
}

/// A DELETE rejected after a backend publish leaves the entry dead: it is not served, and
/// a sweep removes it.
#[tokio::test]
async fn a_rejected_delete_after_a_publish_leaves_the_entry_dead() {
    let fx = fixture(Reply::Result).await;
    let owner = api_key_owner("key-1");
    let opened = open(&fx.table, SESSION, owner.clone()).is_some();
    let served = fx.table.serves(SESSION, &owner);
    let token = fx.table.begin_delete(SESSION, &owner);
    fx.backend
        .send(BackendStatus::Starting { pid: 101 })
        .expect("publish");
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::FORBIDDEN));
    }
    let served_after = fx.table.serves(SESSION, &owner);
    let swept = fx.table.sweep();
    assert_eq!(
        (
            opened,
            served,
            token.is_some(),
            served_after,
            swept,
            fx.table.len()
        ),
        (true, true, true, false, 1, 0)
    );
}

/// A settlement for one incarnation leaves a newer entry for the same session id as it
/// is.
#[tokio::test]
async fn a_settlement_for_an_old_incarnation_leaves_a_newer_entry_unchanged() {
    let fx = fixture(Reply::Result).await;
    let owner = api_key_owner("key-1");
    let first = open(&fx.table, SESSION, owner.clone());
    let token = fx.table.begin_delete(SESSION, &owner);
    fx.table.relayed_not_found(SESSION, first);
    let gone = fx.table.entry(SESSION).is_none();
    let second = open(&fx.table, SESSION, owner);
    let before = state_of(&fx.table, SESSION);
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::OK));
    }
    assert_eq!(
        (
            (first.is_some(), second.is_some()),
            token.is_some(),
            gone,
            second != first,
            state_of(&fx.table, SESSION)
        ),
        ((true, true), true, true, true, before)
    );
}

/// A relayed 404 for a request sent while the session id had no entry leaves an entry
/// opened while that request was in flight as it is.
#[tokio::test]
async fn a_relayed_404_for_a_request_sent_with_no_entry_leaves_a_later_entry_unchanged() {
    let fx = fixture(Reply::Result).await;
    let no_entry_when_sent = fx.table.entry(SESSION).is_none();
    let opened = open(&fx.table, SESSION, api_key_owner("key-1"));
    let before = state_of(&fx.table, SESSION);
    fx.table.relayed_not_found(SESSION, None);
    assert_eq!(
        (
            no_entry_when_sent,
            opened.is_some(),
            state_of(&fx.table, SESSION)
        ),
        (true, true, before)
    );
}

/// A DELETE from another credential of the same user is not tracked and leaves the entry
/// Open at its state version; the owner's own DELETE is tracked.
#[tokio::test]
async fn a_foreign_key_delete_is_not_tracked() {
    let fx = fixture(Reply::Result).await;
    let opened = open(&fx.table, SESSION, api_key_owner("key-1")).is_some();
    let before = state_of(&fx.table, SESSION);
    let foreign = fx.table.begin_delete(SESSION, &api_key_owner("key-2"));
    let after_foreign = state_of(&fx.table, SESSION);
    let own = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    assert_eq!(
        (
            opened,
            foreign.is_some(),
            after_foreign == before,
            before.map(|(state, _)| state),
            own.is_some()
        ),
        (true, false, true, Some(EntryState::Open), true)
    );
}

/// An entry is served only to the credential that opened it: another API key of the same
/// user, or another cookie session of the same user, naming a live entry is not served
/// (its request relays and Python answers), and neither is a credential of the other
/// class.
#[tokio::test]
async fn a_foreign_credential_naming_a_live_entry_is_not_served() {
    let fx = fixture(Reply::Result).await;
    let opened = (
        open(&fx.table, SESSION, api_key_owner("key-1")).is_some(),
        open(&fx.table, OTHER_SESSION, browser_owner("token-a")).is_some(),
    );
    let served: Vec<_> = [
        ("api key session, its key", SESSION, api_key_owner("key-1")),
        (
            "api key session, another key",
            SESSION,
            api_key_owner("key-2"),
        ),
        (
            "api key session, a cookie",
            SESSION,
            browser_owner("token-a"),
        ),
        (
            "cookie session, its cookie",
            OTHER_SESSION,
            browser_owner("token-a"),
        ),
        (
            "cookie session, another cookie",
            OTHER_SESSION,
            browser_owner("token-b"),
        ),
        (
            "cookie session, an api key",
            OTHER_SESSION,
            api_key_owner("key-1"),
        ),
    ]
    .into_iter()
    .map(|(label, session, owner)| (label, fx.table.serves(session, &owner)))
    .collect();
    assert_eq!(
        (opened, served),
        (
            (true, true),
            vec![
                ("api key session, its key", true),
                ("api key session, another key", false),
                ("api key session, a cookie", false),
                ("cookie session, its cookie", true),
                ("cookie session, another cookie", false),
                ("cookie session, an api key", false),
            ]
        )
    );
}

/// A pid change, Stopped, Backoff and Refused each drop every entry once the cleanup task
/// runs.
#[tokio::test]
async fn any_backend_publish_drops_every_entry_once_cleanup_runs() {
    let statuses = [
        BackendStatus::Starting { pid: 101 },
        BackendStatus::Stopped,
        BackendStatus::Backoff {
            delay: Duration::from_secs(1),
        },
        BackendStatus::Refused {
            reason: "fixture refusal".into(),
        },
    ];
    let mut observed = Vec::new();
    for status in statuses {
        let fx = fixture(Reply::Result).await;
        let snapshot = fx.table.snapshot();
        let opened = [SESSION, OTHER_SESSION]
            .iter()
            .filter(|session| {
                fx.table
                    .admit(session, api_key_owner("key-1"), &snapshot)
                    .is_some()
            })
            .count();
        let cleanup = tokio::spawn(Arc::clone(&fx.table).cleanup());
        fx.backend.send(status.clone()).expect("publish");
        let table = Arc::clone(&fx.table);
        let drained = tokio::time::timeout(Duration::from_secs(5), async move {
            while !table.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        cleanup.abort();
        observed.push((format!("{status:?}"), opened, drained, fx.table.len()));
    }
    let expected: Vec<_> = observed
        .iter()
        .map(|(status, ..)| (status.clone(), 2, true, 0))
        .collect();
    assert_eq!(observed, expected);
}

/// Idle expiry drops an entry 1800 s after its last request ended, never while a request
/// is in flight or a relayed GET stream is open. The runtime's cleanup task runs on the
/// same paused clock, so the table is counted before and after the expiry instead of
/// reading how many entries the test's own sweep removed.
#[tokio::test(start_paused = true)]
async fn idle_expiry_drops_only_quiet_entries() {
    let fx = fixture(Reply::Result).await;
    let owner = api_key_owner("key-1");
    let opened = ["quiet", "in flight", "streaming", "recent"]
        .iter()
        .filter(|session| open(&fx.table, session, owner.clone()).is_some())
        .count();
    let in_flight = fx.table.request("in flight");
    let streaming = fx.table.stream("streaming");
    tokio::time::advance(Duration::from_secs(1000)).await;
    drop(fx.table.request("recent"));
    let before_expiry = fx.table.len();
    tokio::time::advance(Duration::from_secs(801)).await;
    fx.table.sweep();
    let swept = (before_expiry, fx.table.len());
    let kept: Vec<_> = ["quiet", "in flight", "streaming", "recent"]
        .iter()
        .map(|session| (*session, fx.table.entry(session).is_some()))
        .collect();
    assert_eq!(
        (
            opened,
            in_flight.is_some(),
            streaming.is_some(),
            swept,
            kept
        ),
        (
            4,
            true,
            true,
            (4, 3),
            vec![
                ("quiet", false),
                ("in flight", true),
                ("streaming", true),
                ("recent", true),
            ]
        )
    );
}

// Through the real front door.

/// Accepts any well-formed key and names one fixed key of `user-1`.
struct FixedKey(&'static str);

impl KeyResolver for FixedKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        let key_id = self.0;
        Box::pin(async move { Ok(Some(key_identity(key_id))) })
    }
}

/// Names no identity for any key, as for a key revoked after it opened a session.
struct Revoked;

impl KeyResolver for Revoked {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Ok(None) })
    }
}

fn auth(resolver: Arc<dyn KeyResolver>) -> Arc<AuthState> {
    Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), PathBuf::new()).expect("auth state"),
    )
}

/// What the stub backend answers to a DELETE, to a POST in a session, and whether its
/// `initialize` result carries an error member beside it.
#[derive(Clone, Copy)]
struct Script {
    delete: u16,
    session_post: u16,
    initialize_error: bool,
}

/// The stub backend's `initialize` answer body for request id `id`: one SSE event with the
/// result, and an error member beside it when `error` is set.
fn initialize_event(id: &Value, error: bool) -> String {
    let mut reply = initialize_result(id);
    if error && let Some(message) = reply.as_object_mut() {
        message.insert(
            "error".into(),
            json!({"code": -32603, "message": "initialize failed"}),
        );
    }
    format!("event: message\ndata: {reply}\n\n")
}

type Shared<T> = Arc<Mutex<T>>;

type StubBody = BoxBody<Bytes, Infallible>;

fn full(bytes: impl Into<Bytes>) -> StubBody {
    Full::new(bytes.into()).boxed()
}

fn stub_answer(
    script: Script,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
) -> Response<StubBody> {
    if *method == Method::DELETE {
        return Response::builder()
            .status(script.delete)
            .body(full(Bytes::new()))
            .expect("a reply");
    }
    let message: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let initialize = message.get("method").and_then(Value::as_str) == Some("initialize");
    if !initialize && headers.contains_key("mcp-session-id") && script.session_post == 404 {
        return Response::builder()
            .status(404)
            .header("content-type", "application/json")
            .body(full(not_found_body().to_string()))
            .expect("a reply");
    }
    let text = if initialize {
        initialize_event(&id, script.initialize_error)
    } else {
        let reply =
            json!({"jsonrpc": "2.0", "id": id, "result": {"content": [], "isError": false}});
        format!("event: message\ndata: {reply}\n\n")
    };
    let mut builder = Response::builder()
        .status(200)
        .header("content-type", "text/event-stream");
    if initialize {
        builder = builder.header("mcp-session-id", SESSION);
    }
    builder.body(full(text)).expect("a reply")
}

/// Once armed, holds the stub backend's answer to the next request in a session until
/// released, and tells the test when that request has arrived.
#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    arrived: Notify,
    release: Notify,
}

impl Gate {
    /// Holds a request in a session when the gate is armed, disarming it.
    async fn pass(&self, parts: &Parts) {
        let in_session = parts.headers.contains_key("mcp-session-id");
        if in_session && self.armed.swap(false, Ordering::SeqCst) {
            self.arrived.notify_one();
            self.release.notified().await;
        }
    }
}

/// A backend that answers by [`Script`], holds at `gate`, and counts what it received.
async fn stub_backend(script: Shared<Script>, gate: Arc<Gate>) -> (SocketAddr, Shared<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let received: Shared<usize> = Arc::default();
    let count = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let script = Arc::clone(&script);
            let count = Arc::clone(&count);
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let script = Arc::clone(&script);
                    let count = Arc::clone(&count);
                    let gate = Arc::clone(&gate);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        *count.lock().expect("count") += 1;
                        gate.pass(&parts).await;
                        let script = *script.lock().expect("script");
                        Ok::<_, Infallible>(stub_answer(
                            script,
                            &parts.method,
                            &parts.headers,
                            &body,
                        ))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

/// Native-mount doors that share one session table, over one stub backend.
struct Doors {
    context: Arc<FamilyContext>,
    backend: SocketAddr,
    script: Shared<Script>,
    received: Shared<usize>,
    gate: Arc<Gate>,
    _status: watch::Sender<BackendStatus>,
    home: tempfile::TempDir,
}

impl Doors {
    async fn new() -> Self {
        Self::with_transport(None).await
    }

    async fn native_transport() -> Self {
        Self::with_transport(Some(McpTransport::Native)).await
    }

    async fn with_transport(transport: Option<McpTransport>) -> Self {
        let script = Arc::new(Mutex::new(Script {
            delete: 200,
            session_post: 200,
            initialize_error: false,
        }));
        let gate = Arc::new(Gate::default());
        let (backend, received) = stub_backend(Arc::clone(&script), Arc::clone(&gate)).await;
        let (status, receiver) = watch::channel(starting());
        let internal = InternalCaller::new(FrontDoorState::new(
            backend,
            BackendState::Down,
            auth(Arc::new(FixedKey("key-1"))),
        ));
        let mut extensions = ContextExtensions::new();
        extensions.insert(Arc::new(internal) as Arc<dyn InternalCall>);
        if let Some(transport) = transport {
            extensions.insert(transport);
        }
        let context = Arc::new(
            ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
                .install(extensions, GatewayMount::Native, no_node_name())
                .await,
        );
        let home = tempfile::tempdir().expect("a temporary gobby home");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.path().join("break_glass"))
            .expect("create the credential file");
        file.write_all(BREAK_GLASS.as_bytes())
            .expect("write the credential file");
        Self {
            context,
            backend,
            script,
            received,
            gate,
            _status: status,
            home,
        }
    }

    fn sessions(&self) -> Arc<SessionTable> {
        sessions_of(&self.context)
    }

    /// A door built with `mount` whose keys resolve through `resolver`.
    fn door(&self, mount: GatewayMount, resolver: Arc<dyn KeyResolver>) -> FrontDoor {
        self.door_with(mount, resolver, None)
    }

    /// A door built with `mount` whose keys resolve through `resolver` and, when given,
    /// whose class A cookies `cookies` verifies.
    fn door_with(
        &self,
        mount: GatewayMount,
        resolver: Arc<dyn KeyResolver>,
        cookies: Option<Arc<SessionCookieVerifier>>,
    ) -> FrontDoor {
        let mut state = FrontDoorState {
            context: Arc::clone(&self.context),
            ..FrontDoorState::new(self.backend, BackendState::Down, auth(resolver))
        }
        .with_credential_home(self.home.path().to_owned());
        if let Some(cookies) = cookies {
            state = state.with_session_cookies(cookies);
        }
        if self.context.extension::<McpTransport>().as_deref() == Some(&McpTransport::Native) {
            state.native_ws = state
                .native_ws
                .with_lifetime_timing(crate::common::channel::channel_timing());
        }
        let table = RouteTable::new(&mount.families(FAMILIES), &BTreeMap::new(), &state);
        FrontDoor::new(state, table)
    }

    fn script(&self, script: Script) {
        *self.script.lock().expect("script") = script;
    }

    fn take_received(&self) -> usize {
        std::mem::take(&mut *self.received.lock().expect("count"))
    }
}

fn request(method: Method, pairs: &[(&str, &str)], body: Option<&Value>) -> Request<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static(HOST));
    for (name, value) in [
        ("origin", ORIGIN),
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
    ]
    .iter()
    .chain(pairs)
    {
        headers.append(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    let body = match body {
        Some(message) => {
            let bytes = message.to_string().into_bytes();
            headers.insert("content-length", HeaderValue::from(bytes.len()));
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    let mut request = Request::builder()
        .method(method)
        .uri("/mcp")
        .body(body)
        .expect("a request");
    *request.headers_mut() = headers;
    request
}

/// Sends one request through `door` and reads its answer whole: status and body.
async fn send(door: &FrontDoor, request: Request<Body>) -> (u16, String) {
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let response = tokio::time::timeout(Duration::from_secs(30), door.handle(request, peer, false))
        .await
        .expect("the front door answers");
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "fixture-client", "version": "1"}}
    })
}

fn bearer_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

/// On the native mount a relayed `initialize` from an API key creates an entry owned by
/// that key; one from break-glass or a class B cookie creates none, and the compiled
/// default mount creates none. Each answer is Python's, relayed.
#[tokio::test]
async fn only_an_api_key_initialize_creates_an_entry_through_the_native_mount() {
    let doors = Doors::new().await;
    let key = bearer_key();
    let class_b = class_b_cookie();
    type Case<'a> = (&'a str, GatewayMount, Vec<(&'a str, &'a str)>);
    let cases: [Case; 4] = [
        (
            "api key, native",
            GatewayMount::Native,
            vec![("authorization", key.as_str())],
        ),
        (
            "api key, default",
            GatewayMount::Proxy,
            vec![("authorization", key.as_str())],
        ),
        (
            "break-glass, native",
            GatewayMount::Native,
            vec![("x-gobby-break-glass", BREAK_GLASS)],
        ),
        (
            "class B cookie, native",
            GatewayMount::Native,
            vec![("cookie", class_b.as_str())],
        ),
    ];
    let sessions = doors.sessions();
    let mut observed = Vec::new();
    for (label, mount, pairs) in cases {
        let door = doors.door_with(mount, Arc::new(FixedKey("key-1")), None);
        let (status, _) = send(&door, request(Method::POST, &pairs, Some(&initialize()))).await;
        let owner = sessions.entry(SESSION).map(|entry| entry.owner);
        observed.push((label, status, doors.take_received(), owner));
        let incarnation = sessions.entry(SESSION).map(|entry| entry.incarnation);
        sessions.relayed_not_found(SESSION, incarnation);
    }
    assert_eq!(
        observed,
        vec![
            ("api key, native", 200, 1, Some(api_key_owner("key-1"))),
            ("api key, default", 200, 1, None),
            ("break-glass, native", 200, 1, None),
            ("class B cookie, native", 200, 1, None),
        ]
    );
}

/// On the native mount an API key's `initialize` that Python answers with an error member
/// beside its result is relayed to the client byte for byte and creates no entry; the same
/// answer without the error member creates one.
#[tokio::test]
async fn an_initialize_answer_carrying_an_error_member_creates_no_entry_through_the_native_mount() {
    let doors = Doors::new().await;
    let key = bearer_key();
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let sessions = doors.sessions();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, error) in [("result alone", false), ("result and error", true)] {
        doors.script(Script {
            delete: 200,
            session_post: 200,
            initialize_error: error,
        });
        let pairs = [("authorization", key.as_str())];
        let answer = send(&door, request(Method::POST, &pairs, Some(&initialize()))).await;
        let owner = sessions.entry(SESSION).map(|entry| entry.owner);
        observed.push((label, answer, doors.take_received(), owner));
        expected.push((
            label,
            (200, initialize_event(&json!(1), error)),
            1,
            (!error).then(|| api_key_owner("key-1")),
        ));
        let incarnation = sessions.entry(SESSION).map(|entry| entry.incarnation);
        sessions.relayed_not_found(SESSION, incarnation);
    }
    assert_eq!(observed, expected);
}

/// On the native mount a relayed `initialize` from a class A cookie creates an entry owned
/// by its cookie session, and the compiled default mount creates none. Each answer is
/// Python's, relayed. The class A session lives in a run database on the test hub.
#[test]
fn a_class_a_initialize_creates_an_entry_only_through_the_native_mount() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-session-fixture-".repeat(3);
    let run = class_a_database(&token);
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
                application_name: "gobby-gdaemon-mcp-session-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let doors = Doors::new().await;
        let cookie = format!("gobby_session={token}");
        let pairs = [("cookie", cookie.as_str())];
        let sessions = doors.sessions();
        let mut observed = Vec::new();
        for (label, mount) in [
            ("class A cookie, native", GatewayMount::Native),
            ("class A cookie, default", GatewayMount::Proxy),
        ] {
            let cookies = Some(Arc::clone(&verifier));
            let door = doors.door_with(mount, Arc::new(FixedKey("key-1")), cookies);
            let (status, _) = send(&door, request(Method::POST, &pairs, Some(&initialize()))).await;
            let owner = sessions.entry(SESSION).map(|entry| entry.owner);
            observed.push((label, status, doors.take_received(), owner));
            let incarnation = sessions.entry(SESSION).map(|entry| entry.incarnation);
            sessions.relayed_not_found(SESSION, incarnation);
        }
        let class_a = OwnerKey::Browser {
            user_id: CLASS_A_USER.into(),
            cookie_session: token_hash(&token),
        };
        assert_eq!(
            observed,
            vec![
                ("class A cookie, native", 200, 1, Some(class_a)),
                ("class A cookie, default", 200, 1, None),
            ]
        );
    });
}

/// Names a fixed key of `user-2` for any well-formed key.
struct SecondUser;

impl KeyResolver for SecondUser {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "user-2".into(),
                ..key_identity("key-9")
            }))
        })
    }
}

/// What each caller's request in an open session answers, how many requests reach the
/// backend for it, and that the entry stays open.
#[tokio::test]
async fn requests_in_a_session_by_caller_through_the_native_mount() {
    let key = bearer_key();
    let bearer = ("authorization", key.as_str());
    let break_glass = ("x-gobby-break-glass", BREAK_GLASS);
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    let first = || Arc::new(FixedKey("key-1")) as Arc<dyn KeyResolver>;
    let another = || Arc::new(FixedKey("key-2")) as Arc<dyn KeyResolver>;
    let second = || Arc::new(SecondUser) as Arc<dyn KeyResolver>;
    let by_key = || Some(api_key_owner("key-1"));
    let by_cookie = || Some(browser_owner("cookie-1"));
    let mut observed = Vec::new();
    for (label, method, resolver, credential, owner) in [
        ("second user", Method::POST, second(), bearer, by_key()),
        ("second user", Method::GET, second(), bearer, by_key()),
        ("second user", Method::DELETE, second(), bearer, by_key()),
        (
            "second user, cookie's",
            Method::POST,
            second(),
            bearer,
            by_cookie(),
        ),
        ("break-glass", Method::POST, first(), break_glass, by_key()),
        ("break-glass", Method::GET, first(), break_glass, by_key()),
        (
            "break-glass",
            Method::DELETE,
            first(),
            break_glass,
            by_key(),
        ),
        ("same user", Method::POST, first(), bearer, by_key()),
        (
            "same user, cookie's",
            Method::POST,
            first(),
            bearer,
            by_cookie(),
        ),
        ("another key", Method::POST, another(), bearer, by_key()),
        ("no entry", Method::POST, second(), bearer, None),
    ] {
        let doors = Doors::new().await;
        let sessions = doors.sessions();
        if let Some(owner) = owner {
            open(&sessions, SESSION, owner).expect("an open entry");
        }
        let body = (method == Method::POST).then_some(&ping);
        let pairs = [
            credential,
            ("mcp-session-id", SESSION),
            ("mcp-protocol-version", PROTOCOL),
        ];
        let door = doors.door(GatewayMount::Native, resolver);
        let (status, _) = send(&door, request(method.clone(), &pairs, body)).await;
        let open = state_of(&sessions, SESSION).map(|(state, _)| state == EntryState::Open);
        observed.push((label, method, status, doors.take_received(), open));
    }
    assert_eq!(
        observed,
        vec![
            ("second user", Method::POST, 404, 0, Some(true)),
            ("second user", Method::GET, 404, 0, Some(true)),
            ("second user", Method::DELETE, 404, 0, Some(true)),
            ("second user, cookie's", Method::POST, 404, 0, Some(true)),
            ("break-glass", Method::POST, 404, 0, Some(true)),
            ("break-glass", Method::GET, 404, 0, Some(true)),
            ("break-glass", Method::DELETE, 404, 0, Some(true)),
            ("same user", Method::POST, 200, 1, Some(true)),
            ("same user, cookie's", Method::POST, 200, 1, Some(true)),
            ("another key", Method::POST, 200, 1, Some(true)),
            ("no entry", Method::POST, 200, 1, None),
        ]
    );
}

/// A second user's request while the owner's DELETE is held at the backend: its answer and
/// how many requests have reached the backend, then the DELETE's answer and the entry.
#[tokio::test]
async fn a_second_users_request_while_the_owners_delete_is_held() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    open(&sessions, SESSION, api_key_owner("key-1")).expect("an open entry");
    let owner = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let second = doors.door(GatewayMount::Native, Arc::new(SecondUser));
    let key = bearer_key();
    let pairs = [
        ("authorization", key.as_str()),
        ("mcp-session-id", SESSION),
        ("mcp-protocol-version", PROTOCOL),
    ];
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    doors.gate.armed.store(true, Ordering::SeqCst);
    let deleted = send(&owner, request(Method::DELETE, &pairs, None));
    let meanwhile = async {
        let arrived = tokio::time::timeout(Duration::from_secs(10), doors.gate.arrived.notified())
            .await
            .is_ok();
        let held = sessions.entry(SESSION).map(|entry| state_name(entry.state));
        let (status, _) = send(&second, request(Method::POST, &pairs, Some(&ping))).await;
        let received = doors.take_received();
        doors.gate.release.notify_one();
        (arrived, held, status, received)
    };
    let ((deleted, _), meanwhile) = tokio::join!(deleted, meanwhile);
    assert_eq!(
        (meanwhile, deleted, sessions.entry(SESSION).is_some()),
        ((true, Some("closing"), 404, 1), 200, false)
    );
}

/// Whether a request sent 1000 s after an entry's last one keeps it past the idle expiry:
/// the owner's does and a second user's does not. The clock stands still only while it is
/// advanced, so no wait on the stub backend moves it.
#[tokio::test]
async fn a_request_that_moves_an_entrys_idle_expiry_by_caller() {
    let key = bearer_key();
    let pairs = [
        ("authorization", key.as_str()),
        ("mcp-session-id", SESSION),
        ("mcp-protocol-version", PROTOCOL),
    ];
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    let mut observed = Vec::new();
    for (label, resolver) in [
        ("owner", Arc::new(FixedKey("key-1")) as Arc<dyn KeyResolver>),
        ("second user", Arc::new(SecondUser)),
    ] {
        let doors = Doors::new().await;
        let sessions = doors.sessions();
        open(&sessions, SESSION, api_key_owner("key-1")).expect("an open entry");
        let door = doors.door(GatewayMount::Native, resolver);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1000)).await;
        tokio::time::resume();
        let (status, _) = send(&door, request(Method::POST, &pairs, Some(&ping))).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(801)).await;
        sessions.sweep();
        tokio::time::resume();
        observed.push((label, status, sessions.entry(SESSION).is_some()));
    }
    assert_eq!(
        observed,
        vec![("owner", 200, true), ("second user", 404, false)]
    );
}

/// The headers of an upgrade to a protocol that is not WebSocket.
const UPGRADE: [(&str, &str); 2] = [("connection", "upgrade"), ("upgrade", "fixture")];

/// What each admitted caller's request with upgrade headers answers, how many requests
/// reach the backend for it, and that the entry stays open.
#[tokio::test]
async fn requests_with_upgrade_headers_by_caller_through_the_native_mount() {
    let key = bearer_key();
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    let first = || Arc::new(FixedKey("key-1")) as Arc<dyn KeyResolver>;
    let second = || Arc::new(SecondUser) as Arc<dyn KeyResolver>;
    let mut observed = Vec::new();
    for (label, method, resolver, entry) in [
        ("second user", Method::GET, second(), true),
        ("second user", Method::POST, second(), true),
        ("owner", Method::GET, first(), true),
        ("owner", Method::POST, first(), true),
        ("no entry", Method::GET, second(), false),
        ("no entry", Method::POST, second(), false),
    ] {
        let doors = Doors::new().await;
        let sessions = doors.sessions();
        if entry {
            open(&sessions, SESSION, api_key_owner("key-1")).expect("an open entry");
        }
        let mut pairs = vec![
            ("authorization", key.as_str()),
            ("mcp-session-id", SESSION),
            ("mcp-protocol-version", PROTOCOL),
        ];
        pairs.extend(UPGRADE);
        let body = (method == Method::POST).then_some(&ping);
        let door = doors.door(GatewayMount::Native, resolver);
        let (status, _) = send(&door, request(method.clone(), &pairs, body)).await;
        let open = state_of(&sessions, SESSION).map(|(state, _)| state == EntryState::Open);
        observed.push((label, method, status, doors.take_received(), open));
    }
    assert_eq!(
        observed,
        vec![
            ("second user", Method::GET, 404, 0, Some(true)),
            ("second user", Method::POST, 404, 0, Some(true)),
            ("owner", Method::GET, 200, 1, Some(true)),
            ("owner", Method::POST, 200, 1, Some(true)),
            ("no entry", Method::GET, 200, 1, None),
            ("no entry", Method::POST, 200, 1, None),
        ]
    );
}

/// A credential the door refuses on a request with upgrade headers gets the door's own
/// refusal, the same whether or not the session has an entry, and nothing reaches the
/// backend. A revoked key's refusal, and the one for no credential, is also the one given
/// without upgrade headers; break-glass is refused only with them.
#[tokio::test]
async fn refused_credentials_with_upgrade_headers_through_the_native_mount() {
    let key = bearer_key();
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    let revoked = ("authorization", key.as_str());
    let break_glass = ("x-gobby-break-glass", BREAK_GLASS);
    let mut observed = Vec::new();
    for (label, credential, cases) in [
        (
            "revoked key",
            Some(revoked),
            &[(true, true), (false, true), (true, false)][..],
        ),
        (
            "no credential",
            None,
            &[(true, true), (false, true), (true, false)],
        ),
        (
            "break-glass",
            Some(break_glass),
            &[(true, true), (false, true)],
        ),
    ] {
        for method in [Method::GET, Method::POST] {
            let body = (method == Method::POST).then_some(&ping);
            let mut answers = Vec::new();
            let mut received = 0;
            let mut kept = true;
            for &(entry, upgrade) in cases {
                let doors = Doors::new().await;
                let sessions = doors.sessions();
                if entry {
                    open(&sessions, SESSION, api_key_owner("key-1")).expect("an open entry");
                }
                let mut pairs = vec![
                    ("mcp-session-id", SESSION),
                    ("mcp-protocol-version", PROTOCOL),
                ];
                pairs.extend(credential);
                if upgrade {
                    pairs.extend(UPGRADE);
                }
                let door = doors.door(GatewayMount::Native, Arc::new(Revoked));
                answers.push(send(&door, request(method.clone(), &pairs, body)).await);
                received += doors.take_received();
                kept &= sessions.entry(SESSION).is_some() == entry;
            }
            let statuses: Vec<_> = answers.iter().map(|(status, _)| *status).collect();
            let equal = answers.windows(2).all(|pair| pair[0] == pair[1]);
            observed.push((label, method, statuses, equal, received, kept));
        }
    }
    assert_eq!(
        observed,
        vec![
            ("revoked key", Method::GET, vec![401; 3], true, 0, true),
            ("revoked key", Method::POST, vec![401; 3], true, 0, true),
            ("no credential", Method::GET, vec![401; 3], true, 0, true),
            ("no credential", Method::POST, vec![401; 3], true, 0, true),
            ("break-glass", Method::GET, vec![401; 2], true, 0, true),
            ("break-glass", Method::POST, vec![401; 2], true, 0, true),
        ]
    );
}

/// What a class B cookie's request in an open session answers by method: its status,
/// whether it carries the confined caller's route refusal, and how many requests reach
/// the backend.
#[tokio::test]
async fn class_b_requests_in_a_session_by_method_through_the_native_mount() {
    let cookie = class_b_cookie();
    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
    let mut observed = Vec::new();
    for (label, method, upgrade) in [
        ("GET", Method::GET, false),
        ("HEAD", Method::HEAD, false),
        ("OPTIONS", Method::OPTIONS, false),
        ("GET, upgrade", Method::GET, true),
        ("POST", Method::POST, false),
        ("DELETE", Method::DELETE, false),
    ] {
        let doors = Doors::new().await;
        open(&doors.sessions(), SESSION, api_key_owner("key-1")).expect("an open entry");
        let mut pairs = vec![
            ("cookie", cookie.as_str()),
            ("mcp-session-id", SESSION),
            ("mcp-protocol-version", PROTOCOL),
        ];
        if upgrade {
            pairs.extend(UPGRADE);
        }
        let body = (method == Method::POST).then_some(&ping);
        let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
        let (status, text) = send(&door, request(method, &pairs, body)).await;
        let refused = text.contains("browser_route_forbidden");
        observed.push((label, status, refused, doors.take_received()));
    }
    assert_eq!(
        observed,
        vec![
            ("GET", 403, true, 0),
            ("HEAD", 403, true, 0),
            ("OPTIONS", 403, true, 0),
            ("GET, upgrade", 403, true, 0),
            ("POST", 200, false, 1),
            ("DELETE", 200, false, 1),
        ]
    );
}

/// A class A cookie of the user whose API key opened the session relays.
#[test]
fn a_class_a_request_in_a_session_its_users_key_opened_relays() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-session-fixture-".repeat(3);
    let run = class_a_database(&token);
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
                application_name: "gobby-gdaemon-mcp-session-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let doors = Doors::new().await;
        let owner = OwnerKey::ApiKey {
            user_id: CLASS_A_USER.into(),
            machine_id: "machine-1".into(),
            key_id: "key-1".into(),
        };
        open(&doors.sessions(), SESSION, owner).expect("an open entry");
        let cookie = format!("gobby_session={token}");
        let pairs = [
            ("cookie", cookie.as_str()),
            ("mcp-session-id", SESSION),
            ("mcp-protocol-version", PROTOCOL),
        ];
        let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
        let key = Arc::new(FixedKey("key-1"));
        let door = doors.door_with(GatewayMount::Native, key, Some(verifier));
        let (status, _) = send(&door, request(Method::POST, &pairs, Some(&ping))).await;
        assert_eq!((status, doors.take_received()), (200, 1));
    });
}

/// A relayed 404 for a session drops its entry; a relayed 200 keeps it.
#[tokio::test]
async fn a_relayed_404_for_a_session_drops_its_entry_through_the_native_mount() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    let opened = open(&sessions, SESSION, api_key_owner("key-1")).is_some();
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}});
    let pairs = [
        ("authorization", key.as_str()),
        ("mcp-session-id", SESSION),
        ("mcp-protocol-version", PROTOCOL),
    ];
    let mut observed = Vec::new();
    for status in [200, 404] {
        doors.script(Script {
            delete: 200,
            session_post: status,
            initialize_error: false,
        });
        let (answered, _) = send(&door, request(Method::POST, &pairs, Some(&call))).await;
        observed.push((
            answered,
            doors.take_received(),
            sessions.entry(SESSION).is_some(),
        ));
    }
    assert_eq!(
        (opened, observed),
        (true, vec![(200, 1, true), (404, 1, false)])
    );
}

fn state_name(state: EntryState) -> &'static str {
    match state {
        EntryState::Open => "open",
        EntryState::Closing { .. } => "closing",
    }
}

/// What one request sent on an older entry saw when a newer entry for the same session
/// id was published while Python's answer to it was held.
struct Raced {
    /// The status the client was answered.
    status: u16,
    /// Whether the request reached the stub backend.
    arrived: bool,
    /// The older entry's state while the request was held.
    held: Option<&'static str>,
    /// How many requests the stub backend had received while the request was held.
    received: usize,
    /// The older entry's incarnation.
    first: Option<u64>,
    /// The newer entry's incarnation.
    second: Option<u64>,
    /// The entry held for the session id once the answer was relayed.
    after: Option<(u64, &'static str)>,
}

/// Through the native mount, sends `method` with `body` in a session key-1 opened, holds
/// Python's answer to it at the stub, publishes a newer entry for the same session id,
/// then releases the answer and relays it whole.
async fn relay_across_a_newer_entry(method: Method, body: Option<&Value>, script: Script) -> Raced {
    let doors = Doors::new().await;
    doors.script(script);
    let sessions = doors.sessions();
    let first = open(&sessions, SESSION, api_key_owner("key-1"));
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let mut pairs = vec![("authorization", key.as_str()), ("mcp-session-id", SESSION)];
    if method == Method::POST {
        pairs.push(("mcp-protocol-version", PROTOCOL));
    }
    doors.gate.armed.store(true, Ordering::SeqCst);
    let relayed = send(&door, request(method, &pairs, body));
    let newer = async {
        let arrived = tokio::time::timeout(Duration::from_secs(10), doors.gate.arrived.notified())
            .await
            .is_ok();
        let held = sessions.entry(SESSION).map(|entry| state_name(entry.state));
        let received = doors.take_received();
        let second = open(&sessions, SESSION, api_key_owner("key-1"));
        doors.gate.release.notify_one();
        (arrived, held, received, second)
    };
    let ((status, _), (arrived, held, received, second)) = tokio::join!(relayed, newer);
    Raced {
        status,
        arrived,
        held,
        received,
        first,
        second,
        after: sessions
            .entry(SESSION)
            .map(|entry| (entry.incarnation, state_name(entry.state))),
    }
}

/// A relayed 404 to a request sent on an older entry leaves a newer entry for the same
/// session id, published before the 404 returned, in place and Open.
#[tokio::test]
async fn a_relayed_404_for_an_older_incarnation_leaves_a_newer_entry_in_place() {
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}});
    let raced = relay_across_a_newer_entry(
        Method::POST,
        Some(&call),
        Script {
            delete: 200,
            session_post: 404,
            initialize_error: false,
        },
    )
    .await;
    assert_eq!(
        (
            raced.status,
            raced.arrived,
            raced.held,
            raced.received,
            (raced.first.is_some(), raced.second.is_some()),
            raced.second != raced.first,
            raced.after
        ),
        (
            404,
            true,
            Some("open"),
            1,
            (true, true),
            true,
            raced.second.map(|incarnation| (incarnation, "open"))
        )
    );
}

/// The owner's tracked DELETE, answered 404 after a newer entry for the same session id
/// was published, settles against the entry it closed and leaves the newer entry in place
/// and Open.
#[tokio::test]
async fn a_tracked_delete_404_for_an_older_incarnation_leaves_a_newer_entry_in_place() {
    let raced = relay_across_a_newer_entry(
        Method::DELETE,
        None,
        Script {
            delete: 404,
            session_post: 200,
            initialize_error: false,
        },
    )
    .await;
    assert_eq!(
        (
            raced.status,
            raced.arrived,
            raced.held,
            raced.received,
            (raced.first.is_some(), raced.second.is_some()),
            raced.second != raced.first,
            raced.after
        ),
        (
            404,
            true,
            Some("closing"),
            1,
            (true, true),
            true,
            raced.second.map(|incarnation| (incarnation, "open"))
        )
    );
}

/// Through the native mount a relayed GET in a session counts as an open stream on its
/// entry, and a relayed POST in it counts in flight, each until its answer is dropped.
#[tokio::test]
async fn relayed_requests_in_a_session_hold_their_entry_until_the_answer_is_dropped() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    let opened = open(&sessions, SESSION, api_key_owner("key-1")).is_some();
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}});
    let pairs = [
        ("authorization", key.as_str()),
        ("mcp-session-id", SESSION),
        ("mcp-protocol-version", PROTOCOL),
    ];
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let counts = || {
        sessions
            .entry(SESSION)
            .map(|entry| (entry.in_flight, entry.open_streams))
    };
    let answer = |request: Request<Body>| {
        tokio::time::timeout(Duration::from_secs(30), door.handle(request, peer, false))
    };
    let stream = answer(request(Method::GET, &pairs, None)).await;
    let streaming = counts();
    drop(stream);
    let streamed = counts();
    let post = answer(request(Method::POST, &pairs, Some(&call))).await;
    let posting = counts();
    drop(post);
    assert_eq!(
        (
            opened,
            streaming,
            streamed,
            posting,
            counts(),
            doors.take_received()
        ),
        (
            true,
            Some((0, 1)),
            Some((0, 0)),
            Some((1, 0)),
            Some((0, 0)),
            2
        )
    );
}

/// Through the native mount the owner's tracked DELETE counts in flight on its entry until
/// its answer is dropped, as every other relayed request in the session does, so idle
/// expiry cannot drop the entry while the DELETE is open.
#[tokio::test]
async fn a_tracked_delete_counts_in_flight_until_its_answer_is_dropped() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    let opened = open(&sessions, SESSION, api_key_owner("key-1")).is_some();
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let pairs = [("authorization", key.as_str()), ("mcp-session-id", SESSION)];
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let in_flight = || sessions.entry(SESSION).map(|entry| entry.in_flight);
    let mut observed = Vec::new();
    for (label, delete) in [("refused", 403), ("ambiguous", 503)] {
        doors.script(Script {
            delete,
            session_post: 200,
            initialize_error: false,
        });
        let answer = tokio::time::timeout(
            Duration::from_secs(30),
            door.handle(request(Method::DELETE, &pairs, None), peer, false),
        )
        .await
        .expect("the front door answers");
        let held = (answer.status().as_u16(), in_flight());
        drop(answer);
        observed.push((label, held, in_flight(), doors.take_received()));
    }
    assert_eq!(
        (opened, observed),
        (
            true,
            vec![
                ("refused", (403, Some(1)), Some(0), 1),
                ("ambiguous", (503, Some(1)), Some(0), 1),
            ]
        )
    );
}

/// The owner's DELETE is tracked and settles on Python's answer: a 403 reopens the entry
/// with its state version moved twice, and a 200 removes it. Another key's DELETE is
/// relayed untracked and leaves the entry as it was.
#[tokio::test]
async fn a_tracked_delete_through_the_native_mount_settles_on_pythons_answer() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    let opened = open(&sessions, SESSION, api_key_owner("key-1")).is_some();
    let own = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let foreign = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-2")));
    let key = bearer_key();
    let pairs = [("authorization", key.as_str()), ("mcp-session-id", SESSION)];
    let start = state_of(&sessions, SESSION);
    let mut observed = Vec::new();
    for (label, door, delete) in [
        ("foreign, refused", &foreign, 403),
        ("own, refused", &own, 403),
        ("own, confirmed", &own, 200),
    ] {
        doors.script(Script {
            delete,
            session_post: 200,
            initialize_error: false,
        });
        let (status, _) = send(door, request(Method::DELETE, &pairs, None)).await;
        let state = state_of(&sessions, SESSION)
            .map(|(state, version)| (state, start.map(|(_, start)| version - start)));
        observed.push((label, status, doors.take_received(), state));
    }
    assert_eq!(
        (opened, observed),
        (
            true,
            vec![
                (
                    "foreign, refused",
                    403,
                    1,
                    Some((EntryState::Open, Some(0)))
                ),
                ("own, refused", 403, 1, Some((EntryState::Open, Some(2)))),
                ("own, confirmed", 200, 1, None),
            ]
        )
    );
}

/// A key revoked after it opened a session is refused 401 by the front door on its next
/// request; nothing is relayed and the entry is unchanged.
#[tokio::test]
async fn a_key_revoked_after_initialize_is_refused_and_leaves_the_entry() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    let opened = open(&sessions, SESSION, api_key_owner("key-1")).is_some();
    let before = state_of(&sessions, SESSION);
    let door = doors.door(GatewayMount::Native, Arc::new(Revoked));
    let key = bearer_key();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "probe", "arguments": {}}});
    let pairs = [
        ("authorization", key.as_str()),
        ("mcp-session-id", SESSION),
        ("mcp-protocol-version", PROTOCOL),
    ];
    let (status, _) = send(&door, request(Method::POST, &pairs, Some(&call))).await;
    assert_eq!(
        (
            opened,
            status,
            doors.take_received(),
            state_of(&sessions, SESSION),
            before.is_some()
        ),
        (true, 401, 0, before, true)
    );
}
