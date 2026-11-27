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
    BackendStatus, ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions,
    FamilyContext, FramePublisher, PublishRefused, config_channel,
};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::cookie::token_hash;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::session::{
    DeleteAnswer, EffectBarrier, EntryState, OwnerKey, PROBE_ID_PREFIX, PendingInitialize,
    ProbeOutcome, SessionTable, Settlement, Stale, Ticket, session_not_found,
};
use gobby_daemon::mcp::surface::GatewayMount;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// The session id every fixture entry and the stub backend's `initialize` use.
const SESSION: &str = "stub-session-1";

/// A second session id for a control entry beside [`SESSION`].
const OTHER_SESSION: &str = "stub-session-2";

const PROTOCOL: &str = "2025-06-18";

const ORIGIN: &str = "http://localhost:5173";

const HOST: &str = "127.0.0.1:60887";

const PEER: &str = "127.0.0.1:4000";

const BREAK_GLASS: &str = "fixture-break-glass-credential";

const CLASS_B_COOKIE: &str = "gobby_session=browser-testing.fixture.token";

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
            let reply = *self.reply.lock().expect("reply");
            Ok(match reply {
                Reply::Result => json_response(200, &result),
                Reply::ResultSse => sse_response(format!("event: message\ndata: {result}\n\n")),
                Reply::Error => json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
                ),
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

/// One table over its own backend status channel and fake internal caller.
struct Fixture {
    table: Arc<SessionTable>,
    backend: watch::Sender<BackendStatus>,
    internal: Arc<FakeInternal>,
    gap: Arc<Gap>,
}

fn fixture(reply: Reply) -> Fixture {
    let (backend, receiver) = watch::channel(starting());
    let internal = FakeInternal::new(reply);
    let gap = Arc::new(Gap::default());
    let table = Arc::new(SessionTable::new(
        receiver,
        Arc::clone(&internal) as Arc<dyn InternalCall>,
        Some(Arc::clone(&gap) as Arc<dyn EffectBarrier>),
    ));
    Fixture {
        table,
        backend,
        internal,
        gap,
    }
}

/// Publishes an entry for `session` owned by `owner`, asserting it was created.
fn open(table: &SessionTable, session: &str, owner: OwnerKey) -> u64 {
    let snapshot = table.snapshot();
    let incarnation = table.admit(session, owner, &snapshot);
    assert!(
        incarnation.is_some(),
        "a correlated initialize result on an unchanged backend creates an entry for {session}"
    );
    incarnation.unwrap_or_default()
}

/// Probes `session` on key-1's credentials, asserting it proceeded.
async fn ticket(table: &SessionTable, session: &str) -> Ticket {
    let outcome = table
        .probe(&parts_with(api_key_extensions("key-1")), session)
        .await;
    let outcome_name = outcome_name(&outcome);
    assert_eq!(outcome_name, "proceed", "a correlated ping result proceeds");
    match outcome {
        ProbeOutcome::Proceed(ticket) => ticket,
        _ => unreachable!("asserted above"),
    }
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
                Some(VerifiedCredential::BrowserConfinedCookie(
                    "browser-testing.fixture.token".into(),
                )),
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
    let browser = |token: &str| OwnerKey::Browser {
        user_id: "user-1".into(),
        cookie_session: token_hash(token),
    };
    let expected = vec![
        ("api key 1", Some(api_key_owner("key-1"))),
        ("api key 2", Some(api_key_owner("key-2"))),
        ("cookie a", Some(browser("token-a"))),
        ("cookie b", Some(browser("token-b"))),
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

/// Sends `handshake` through a fresh table's tee and reads it whole: whether an entry was
/// created, and the fingerprint of what the client got (`None` when the stream broke).
async fn tee(handshake: Handshake) -> (bool, Option<(usize, u64)>) {
    let fx = fixture(Reply::Result);
    let pending = PendingInitialize {
        request_id: json!(1),
        owner: api_key_owner("key-1"),
        snapshot: fx.table.snapshot(),
    };
    let response = fx.table.tee_initialize(pending, handshake.response());
    let read = response
        .into_body()
        .collect()
        .await
        .ok()
        .map(|body| fingerprint(&body.to_bytes()));
    (fx.table.entry(SESSION).is_some(), read)
}

/// The tee creates an entry only from the JSON-RPC response whose id matches the
/// `initialize`, carrying a result with a protocol version, seen within 64 KiB, and the
/// client gets the answer unchanged either way.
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
    let cases = [
        ("json result", Handshake::json(&ok), true),
        (
            "sse result after a notification",
            Handshake::sse(ok_sse),
            true,
        ),
        (
            "error member",
            Handshake::json(
                &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "bad"}}),
            ),
            false,
        ),
        (
            "mismatched id",
            Handshake::json(&initialize_result(&json!(2))),
            false,
        ),
        (
            "result without a protocol version",
            Handshake::json(&json!({"jsonrpc": "2.0", "id": 1, "result": {}})),
            false,
        ),
        ("no session id", no_header, false),
        ("ended before the result", truncated, false),
        ("broken before the result", broken, false),
        ("more than 64 KiB first", Handshake::sse(preamble), false),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, handshake, creates) in cases {
        let sent = handshake.bytes();
        let (created, read) = tee(handshake).await;
        observed.push((label, created, read));
        expected.push((label, creates, sent));
    }
    assert_eq!(observed, expected);
}

/// A client that stops reading before the result creates nothing; one that reads the same
/// answer whole does.
#[tokio::test]
async fn a_client_disconnect_before_the_initialize_result_creates_no_entry() {
    let fx = fixture(Reply::Result);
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
    let fx = fixture(Reply::Result);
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
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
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
        (outcome_name(&outcome), outcome_name(&unknown), ids, shapes),
        (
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
        let fx = fixture(reply);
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

/// A proceeding probe's ticket passes the check and the commit, and the commit holds the
/// entry in flight until its guard drops.
#[tokio::test]
async fn a_proceeding_probe_yields_a_ticket_that_checks_and_commits() {
    let fx = fixture(Reply::Result);
    let incarnation = open(&fx.table, SESSION, api_key_owner("key-1"));
    let ticket = ticket(&fx.table, SESSION).await;
    let checked = fx.table.check(&ticket);
    let guard = fx.table.commit(&ticket);
    let held = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    drop(guard);
    let released = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    assert_eq!(
        (
            ticket.session_id().to_owned(),
            ticket.incarnation(),
            checked,
            held,
            released
        ),
        (SESSION.to_owned(), incarnation, Ok(()), Some(1), Some(0))
    );
}

/// With the cleanup task parked, a DELETE, a replacement publish, or two publishes that
/// coalesce back to the original value in the gap between probe and commit each make the
/// commit stale once; with nothing in the gap it commits.
#[tokio::test]
async fn anything_in_the_gap_between_probe_and_commit_makes_the_commit_stale() {
    let mut observed = Vec::new();
    for gap in ["nothing", "delete", "replacement", "coalesced pair"] {
        let fx = fixture(Reply::Result);
        open(&fx.table, SESSION, api_key_owner("key-1"));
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
        let committed = fx.table.fence(&ticket).await.map(drop);
        observed.push((gap, committed, fx.gap.runs()));
    }
    assert_eq!(
        observed,
        vec![
            ("nothing", Ok(()), 1),
            ("delete", Err(Stale), 1),
            ("replacement", Err(Stale), 1),
            ("coalesced pair", Err(Stale), 1),
        ]
    );
}

/// A publish between the probe and the policy pass fails the check, so the request
/// relays before the policy runs.
#[tokio::test]
async fn a_failed_check_before_the_policy_pass_relays() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let ticket = ticket(&fx.table, SESSION).await;
    let before = fx.table.check(&ticket);
    fx.backend
        .send(BackendStatus::Starting { pid: 101 })
        .expect("publish");
    let after = fx.table.check(&ticket);
    assert_eq!((before, after), (Ok(()), Err(Stale)));
}

/// A commit taken before a DELETE is marked runs to completion; the DELETE then removes
/// the entry on its confirmation.
#[tokio::test]
async fn a_commit_taken_before_a_delete_runs_to_completion() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let ticket = ticket(&fx.table, SESSION).await;
    let guard = fx.table.commit(&ticket);
    let committed = guard.is_ok();
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    let in_flight = fx.table.entry(SESSION).map(|entry| entry.in_flight);
    drop(guard);
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::OK));
    }
    assert_eq!(
        (
            committed,
            token.is_some(),
            in_flight,
            fx.table.entry(SESSION).is_some()
        ),
        (true, true, Some(1), false)
    );
}

/// While a DELETE is unsettled the entry is not served and the check and commit are
/// stale. A rejection reopens it with a new state version, so the old ticket stays stale
/// and a fresh probe's ticket passes.
#[tokio::test]
async fn check_and_commit_are_stale_while_a_delete_is_unsettled() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let old = ticket(&fx.table, SESSION).await;
    let owner = api_key_owner("key-1");
    let token = fx.table.begin_delete(SESSION, &owner);
    let closing = (
        state_of(&fx.table, SESSION).map(|(state, _)| state),
        fx.table.serves(SESSION, &owner),
        fx.table.check(&old),
        fx.table.commit(&old).map(drop),
    );
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::FORBIDDEN));
    }
    let reopened = (
        fx.table.serves(SESSION, &owner),
        fx.table.check(&old),
        fx.table.commit(&old).map(drop),
    );
    let fresh = ticket(&fx.table, SESSION).await;
    assert_eq!(
        (closing, reopened, fx.table.check(&fresh)),
        (
            (Some(EntryState::Closing), false, Err(Stale), Err(Stale)),
            (true, Err(Stale), Err(Stale)),
            Ok(())
        )
    );
}

/// A DELETE Python refused (a bad Origin's 403) keeps the session; the next call's probe
/// passes and it commits once.
#[tokio::test]
async fn a_rejected_delete_keeps_the_session_for_the_next_native_call() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let token = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::FORBIDDEN));
    }
    let state = state_of(&fx.table, SESSION).map(|(state, _)| state);
    let ticket = ticket(&fx.table, SESSION).await;
    let committed = fx.table.commit(&ticket).map(drop);
    assert_eq!(
        (token.is_some(), state, committed),
        (true, Some(EntryState::Open), Ok(()))
    );
}

/// A DELETE whose outcome is unknown (a transport error) reopens the entry; the next
/// probe's 404 then drops it and relays.
#[tokio::test]
async fn an_ambiguous_delete_reopens_until_a_probe_meets_404() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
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
            token.is_some(),
            reopened,
            outcome_name(&outcome),
            fx.table.entry(SESSION).is_some()
        ),
        (true, Some(EntryState::Open), "gone", false)
    );
}

/// After an ambiguous DELETE a successful probe issues a fresh ticket, which commits;
/// a ticket from before the DELETE stays stale.
#[tokio::test]
async fn after_an_ambiguous_delete_a_fresh_probe_revalidates() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let old = ticket(&fx.table, SESSION).await;
    if let Some(token) = fx.table.begin_delete(SESSION, &api_key_owner("key-1")) {
        fx.table.settle_delete(token, DeleteAnswer::Failed);
    }
    let fresh = ticket(&fx.table, SESSION).await;
    assert_eq!(
        (
            fx.table.commit(&old).map(drop),
            fx.table.commit(&fresh).map(drop),
            fresh.state_version() > old.state_version()
        ),
        (Err(Stale), Ok(()), true)
    );
}

/// A 401 settles as a rejection and a 204 as unknown: each reopens the entry and moves its
/// state version twice (to Closing and back).
#[test]
fn a_401_and_a_204_to_a_tracked_delete_reopen_the_entry() {
    let mut observed = Vec::new();
    for status in [StatusCode::UNAUTHORIZED, StatusCode::NO_CONTENT] {
        let fx = fixture(Reply::Result);
        open(&fx.table, SESSION, api_key_owner("key-1"));
        let before = state_of(&fx.table, SESSION).map(|(_, version)| version);
        if let Some(token) = fx.table.begin_delete(SESSION, &api_key_owner("key-1")) {
            fx.table.settle_delete(token, DeleteAnswer::Status(status));
        }
        let after = state_of(&fx.table, SESSION);
        observed.push((
            status.as_u16(),
            after.map(|(state, _)| state),
            after.zip(before).map(|((_, after), before)| after - before),
        ));
    }
    assert_eq!(
        observed,
        vec![
            (401, Some(EntryState::Open), Some(2)),
            (204, Some(EntryState::Open), Some(2)),
        ]
    );
}

/// Two overlapping DELETEs, the first rejected and the second confirmed, leave the entry
/// gone in either settlement order; the rejection never reopens a newer DELETE's mark.
#[test]
fn overlapping_deletes_end_with_the_entry_gone_in_either_order() {
    let rejected = DeleteAnswer::Status(StatusCode::FORBIDDEN);
    let confirmed = DeleteAnswer::Status(StatusCode::OK);
    let mut observed = Vec::new();
    for rejection_first in [true, false] {
        let fx = fixture(Reply::Result);
        open(&fx.table, SESSION, api_key_owner("key-1"));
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
        observed.push((rejection_first, between, fx.table.entry(SESSION).is_some()));
    }
    assert_eq!(
        observed,
        vec![
            (true, Some(EntryState::Closing), false),
            (false, None, false),
        ]
    );
}

/// A DELETE rejected after a backend publish leaves the entry dead: it is not served, and
/// a sweep removes it.
#[test]
fn a_rejected_delete_after_a_publish_leaves_the_entry_dead() {
    let fx = fixture(Reply::Result);
    let owner = api_key_owner("key-1");
    open(&fx.table, SESSION, owner.clone());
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
        (served, token.is_some(), served_after, swept, fx.table.len()),
        (true, true, false, 1, 0)
    );
}

/// A settlement for one incarnation leaves a newer entry for the same session id as it
/// is.
#[test]
fn a_settlement_for_an_old_incarnation_leaves_a_newer_entry_unchanged() {
    let fx = fixture(Reply::Result);
    let owner = api_key_owner("key-1");
    let first = open(&fx.table, SESSION, owner.clone());
    let token = fx.table.begin_delete(SESSION, &owner);
    fx.table.relayed_not_found(SESSION);
    let gone = fx.table.entry(SESSION).is_none();
    let second = open(&fx.table, SESSION, owner);
    let before = state_of(&fx.table, SESSION);
    if let Some(token) = token {
        fx.table
            .settle_delete(token, DeleteAnswer::Status(StatusCode::OK));
    }
    assert_eq!(
        (
            token.is_some(),
            gone,
            second != first,
            state_of(&fx.table, SESSION)
        ),
        (true, true, true, before)
    );
}

/// A DELETE from another credential of the same user is not tracked and leaves the entry
/// Open at its state version; the owner's own DELETE is tracked.
#[test]
fn a_foreign_key_delete_is_not_tracked() {
    let fx = fixture(Reply::Result);
    open(&fx.table, SESSION, api_key_owner("key-1"));
    let before = state_of(&fx.table, SESSION);
    let foreign = fx.table.begin_delete(SESSION, &api_key_owner("key-2"));
    let after_foreign = state_of(&fx.table, SESSION);
    let own = fx.table.begin_delete(SESSION, &api_key_owner("key-1"));
    assert_eq!(
        (
            foreign.is_some(),
            after_foreign == before,
            before.map(|(state, _)| state),
            own.is_some()
        ),
        (false, true, Some(EntryState::Open), true)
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
        let fx = fixture(Reply::Result);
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
/// is in flight or a relayed GET stream is open.
#[tokio::test(start_paused = true)]
async fn idle_expiry_drops_only_quiet_entries() {
    let fx = fixture(Reply::Result);
    let owner = api_key_owner("key-1");
    for session in ["quiet", "in flight", "streaming", "recent"] {
        open(&fx.table, session, owner.clone());
    }
    let in_flight = fx.table.request("in flight");
    let streaming = fx.table.stream("streaming");
    tokio::time::advance(Duration::from_secs(1000)).await;
    drop(fx.table.request("recent"));
    tokio::time::advance(Duration::from_secs(801)).await;
    let swept = fx.table.sweep();
    let kept: Vec<_> = ["quiet", "in flight", "streaming", "recent"]
        .iter()
        .map(|session| (*session, fx.table.entry(session).is_some()))
        .collect();
    assert_eq!(
        (in_flight.is_some(), streaming.is_some(), swept, kept),
        (
            true,
            true,
            1,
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

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// What the stub backend answers to a DELETE and to a POST in a session.
#[derive(Clone, Copy)]
struct Script {
    delete: u16,
    session_post: u16,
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
    let reply = if initialize {
        initialize_result(&id)
    } else {
        json!({"jsonrpc": "2.0", "id": id, "result": {"content": [], "isError": false}})
    };
    let mut builder = Response::builder()
        .status(200)
        .header("content-type", "text/event-stream");
    if initialize {
        builder = builder.header("mcp-session-id", SESSION);
    }
    builder
        .body(full(format!("event: message\ndata: {reply}\n\n")))
        .expect("a reply")
}

/// A backend that answers by [`Script`] and counts what it received.
async fn stub_backend(script: Shared<Script>) -> (SocketAddr, Shared<usize>) {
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
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let script = Arc::clone(&script);
                    let count = Arc::clone(&count);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        *count.lock().expect("count") += 1;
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
    _status: watch::Sender<BackendStatus>,
    home: tempfile::TempDir,
}

impl Doors {
    async fn new() -> Self {
        let script = Arc::new(Mutex::new(Script {
            delete: 200,
            session_post: 200,
        }));
        let (backend, received) = stub_backend(Arc::clone(&script)).await;
        let (status, receiver) = watch::channel(starting());
        let internal = InternalCaller::new(FrontDoorState::new(
            backend,
            BackendState::Down,
            auth(Arc::new(FixedKey("key-1"))),
        ));
        let table = SessionTable::new(receiver.clone(), Arc::new(internal), None);
        let mut extensions = ContextExtensions::new();
        extensions.insert(table);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = Arc::new(FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: Some(receiver),
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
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
            _status: status,
            home,
        }
    }

    fn sessions(&self) -> Arc<SessionTable> {
        let table = self.context.extension::<SessionTable>();
        assert!(table.is_some(), "the context holds the session table");
        table.unwrap_or_else(|| unreachable!("asserted above"))
    }

    /// A door built with `mount` whose keys resolve through `resolver`.
    fn door(&self, mount: GatewayMount, resolver: Arc<dyn KeyResolver>) -> FrontDoor {
        let state = FrontDoorState {
            context: Arc::clone(&self.context),
            ..FrontDoorState::new(self.backend, BackendState::Down, auth(resolver))
        }
        .with_credential_home(self.home.path().to_owned());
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
async fn only_an_api_key_or_class_a_initialize_creates_an_entry_through_the_native_mount() {
    let doors = Doors::new().await;
    let key = bearer_key();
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
            vec![("cookie", CLASS_B_COOKIE)],
        ),
    ];
    let sessions = doors.sessions();
    let mut observed = Vec::new();
    for (label, mount, pairs) in cases {
        let door = doors.door(mount, Arc::new(FixedKey("key-1")));
        let (status, _) = send(&door, request(Method::POST, &pairs, Some(&initialize()))).await;
        let owner = sessions.entry(SESSION).map(|entry| entry.owner);
        observed.push((label, status, doors.take_received(), owner));
        sessions.relayed_not_found(SESSION);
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

/// A relayed 404 for a session drops its entry; a relayed 200 keeps it.
#[tokio::test]
async fn a_relayed_404_for_a_session_drops_its_entry_through_the_native_mount() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    open(&sessions, SESSION, api_key_owner("key-1"));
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
        });
        let (answered, _) = send(&door, request(Method::POST, &pairs, Some(&call))).await;
        observed.push((
            answered,
            doors.take_received(),
            sessions.entry(SESSION).is_some(),
        ));
    }
    assert_eq!(observed, vec![(200, 1, true), (404, 1, false)]);
}

/// The owner's DELETE is tracked and settles on Python's answer: a 403 reopens the entry
/// with its state version moved twice, and a 200 removes it. Another key's DELETE is
/// relayed untracked and leaves the entry as it was.
#[tokio::test]
async fn a_tracked_delete_through_the_native_mount_settles_on_pythons_answer() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    open(&sessions, SESSION, api_key_owner("key-1"));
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
        });
        let (status, _) = send(door, request(Method::DELETE, &pairs, None)).await;
        let state = state_of(&sessions, SESSION)
            .map(|(state, version)| (state, start.map(|(_, start)| version - start)));
        observed.push((label, status, doors.take_received(), state));
    }
    assert_eq!(
        observed,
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
    );
}

/// A key revoked after it opened a session is refused 401 by the front door on its next
/// request; nothing is relayed and the entry is unchanged.
#[tokio::test]
async fn a_key_revoked_after_initialize_is_refused_and_leaves_the_entry() {
    let doors = Doors::new().await;
    let sessions = doors.sessions();
    open(&sessions, SESSION, api_key_owner("key-1"));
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
            status,
            doors.take_received(),
            state_of(&sessions, SESSION),
            before.is_some()
        ),
        (401, 0, before, true)
    );
}
