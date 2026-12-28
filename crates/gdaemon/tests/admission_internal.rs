//! The internal caller class and daemon-owned execution at the front door.
//!
//! No request header yields an internal or daemon-owned caller. A native family calls the
//! Python backend through `InternalCall::forward`, whose principal is only the credential
//! admission verified on the inbound request: the outgoing request loses Authorization,
//! Cookie, the front-door proof, the break-glass proof, the identity, session selector,
//! project and pipeline execution headers, and every hop-by-hop field, and then only the
//! verified credential's own set is stamped. The CLI-internal marker and a runtime grant are
//! not credentials the front door verified: family code sets them on purpose and Python
//! checks a grant against the forwarded principal, so both pass through. A request with no
//! verified credential is
//! unbound, daemon-owned execution has no backend endpoint to call, and a class B credential
//! confines its caller to native surfaces because the backend cannot verify a forwarded
//! class B cookie, so all three are refused before anything reaches the backend.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{
    self, Admission, AgentClaims, Caller, InternalCall, InternalCallError, OutboundRequest, Refusal,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BROWSER_COOKIE_PREFIX, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const HOST: &str = "127.0.0.1:60887";
const LOOPBACK_PEER: &str = "127.0.0.1:4100";
const BACKEND: &str = "backend";
const NATIVE: &str = "native";
/// The backend secret the test doors share with Python.
const SECRET: &str = "boot-secret";

/// A path under Python's protected `/api/` prefix that the probe family serves.
const PROTECTED_ITEM: &str = "/api/internal-probe/item";
/// A path outside every protected prefix that the probe family serves.
const OPEN_ITEM: &str = "/internal-probe/item";

/// The outbound request every forwarding row sends.
const OUT_PATH: &str = "/api/sessions/list";
const OUT_QUERY: &str = "limit=5";
const OUT_BODY: &str = "{\"a\":1}";

/// The four session selector headers.
const SELECTORS: [(&str, &str); 4] = [
    ("x-gobby-session-id", "forged-session"),
    ("x-gobby-agent-run-id", "forged-run"),
    ("x-gobby-managed-execution-id", "forged-execution"),
    (
        "x-gobby-terminal-context",
        "{\"session_id\":\"forged-session\"}",
    ),
];

/// Every client identity, proof, credential, project and execution header that is not a
/// session selector, with forged values, plus the proxy's fixed hop-by-hop set and a field
/// that `Connection` names. No `Connection` token is `upgrade`, so a door request carrying
/// these is not a protocol switch.
const FORGED: [(&str, &str); 18] = [
    ("authorization", "Bearer forged-bearer"),
    ("cookie", "gobby_session=forged-cookie"),
    ("x-gobby-user-id", "forged-user"),
    ("x-gobby-machine-id", "forged-machine"),
    ("x-gobby-key-id", "forged-key"),
    ("x-gobby-front-door", "forged-secret"),
    ("x-gobby-break-glass", "bg-forged"),
    ("x-gobby-project-id", "forged-project"),
    ("x-gobby-caller-project-id", "forged-caller-project"),
    ("x-gobby-pipeline-execution-id", "forged-pipeline"),
    ("x-gobby-pipeline-execution-step", "forged-step"),
    ("keep-alive", "timeout=5"),
    ("proxy-connection", "keep-alive"),
    ("connection", "x-forged-hop"),
    ("x-forged-hop", "forged-hop"),
    ("te", "trailers"),
    ("transfer-encoding", "chunked"),
    ("upgrade", "h2c"),
];

/// Headers the outgoing request keeps: two that identify nobody, and the CLI-internal marker
/// and runtime grant that family code sets on purpose.
const KEPT: [(&str, &str); 4] = [
    ("content-type", "application/json"),
    ("x-gobby-cli-internal", "1"),
    ("x-gobby-runtime-grant", "grant-1"),
    ("x-request-tag", "tag-1"),
];

/// One request the backend received: the method, the path and query, every header but
/// `host` and `content-length` (sorted), and the body.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Received {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

type Seen = Arc<Mutex<Vec<Received>>>;

/// A backend that answers every request with 200 `backend` and records it.
async fn recording_backend() -> (SocketAddr, Seen) {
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
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        record
                            .lock()
                            .expect("backend record")
                            .push(received(&parts, &body));
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

fn received(parts: &Parts, body: &[u8]) -> Received {
    let mut headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "host" | "content-length"))
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    Received {
        method: parts.method.to_string(),
        target: parts
            .uri
            .path_and_query()
            .map_or_else(String::new, |value| value.as_str().to_owned()),
        headers,
        body: String::from_utf8_lossy(body).into_owned(),
    }
}

fn take_received(seen: &Seen) -> Vec<Received> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// What the backend should receive for the outbound request: the kept headers plus
/// `stamped`.
fn expected_received(stamped: &[(&str, &str)]) -> Received {
    let mut headers: Vec<(String, String)> = KEPT
        .iter()
        .chain(stamped)
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    headers.sort();
    Received {
        method: "POST".into(),
        target: format!("{OUT_PATH}?{OUT_QUERY}"),
        headers,
        body: OUT_BODY.into(),
    }
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    headers
}

/// The outbound request every forwarding row sends: its own kept headers plus every
/// forged identity, selector and execution header.
fn outbound() -> OutboundRequest {
    let pairs: Vec<(&str, &str)> = KEPT
        .iter()
        .chain(FORGED.iter())
        .chain(SELECTORS.iter())
        .copied()
        .collect();
    OutboundRequest {
        method: Method::POST,
        path: OUT_PATH.into(),
        query: Some(OUT_QUERY.into()),
        headers: header_map(&pairs),
        body: Body::from(OUT_BODY),
    }
}

/// The outcome of an internal call: the backend's status and body, or the refusal.
async fn forwarded(
    caller: &InternalCaller,
    inbound: &Parts,
) -> Result<(u16, String), InternalCallError> {
    let response = caller.forward(inbound, outbound()).await?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

fn answered() -> Result<(u16, String), InternalCallError> {
    Ok((200, BACKEND.to_owned()))
}

/// Inbound parts carrying `pairs` as headers and each of `extensions`.
fn inbound(
    pairs: &[(&str, &str)],
    admitted: Option<Admission>,
    credential: Option<VerifiedCredential>,
) -> Parts {
    let mut parts = Request::new(()).into_parts().0;
    parts.headers = header_map(pairs);
    if let Some(admitted) = admitted {
        parts.extensions.insert(admitted);
    }
    if let Some(credential) = credential {
        parts.extensions.insert(credential);
    }
    parts
}

fn key_identity() -> KeyIdentity {
    KeyIdentity {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    }
}

fn api_key_caller() -> Caller {
    Caller::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    }
}

fn agent_caller(kind: &str, agent_run_id: Option<&str>) -> Caller {
    Caller::Agent(AgentClaims {
        kind: kind.into(),
        session_id: "sess-1".into(),
        project_id: "proj-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: agent_run_id.map(str::to_owned),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    })
}

/// The stamped set an admitted API key carries: its identity and the backend secret.
const API_KEY_STAMP: [(&str, &str); 4] = [
    ("x-gobby-front-door", SECRET),
    ("x-gobby-key-id", "key-1"),
    ("x-gobby-machine-id", "machine-1"),
    ("x-gobby-user-id", "user-1"),
];

/// Resolves every well-formed key to `user-1` on `machine-1` with key `key-1`.
struct Keys;

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Ok(Some(key_identity())) })
    }
}

fn state(backend: SocketAddr) -> FrontDoorState {
    let auth = Arc::new(
        AuthState::new(SECRET.into(), Some(Arc::new(Keys)), Default::default())
            .expect("auth state"),
    );
    FrontDoorState::new(backend, BackendState::Down, auth)
}

/// Every backing capability is live.
struct AlwaysLive;

impl CapabilityLiveness for AlwaysLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// `state` with class B cookies owned by the native registry.
fn native_owner_state(backend: SocketAddr) -> FrontDoorState {
    state(backend).with_browser_testing(
        BrowserTestingOwner::Native,
        Arc::new(BrowserTestingRegistry::new()),
        Arc::new(AlwaysLive),
    )
}

/// A route-table family that claims every request and keeps the parts its handler saw.
struct Probe {
    seen: Arc<Mutex<Vec<Parts>>>,
}

impl Probe {
    fn leak() -> &'static Probe {
        Box::leak(Box::new(Probe {
            seen: Arc::default(),
        }))
    }

    fn take_seen(&self) -> Vec<Parts> {
        std::mem::take(&mut *self.seen.lock().expect("probe record"))
    }
}

impl RouteFamily<FrontDoorState> for Probe {
    fn name(&self) -> &'static str {
        "internal_probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/internal-probe", "/internal-probe"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let seen = Arc::clone(&self.seen);
        let handler = move |request: Request<Body>| {
            let seen = Arc::clone(&seen);
            async move {
                let (parts, _) = request.into_parts();
                seen.lock().expect("probe record").push(parts);
                NATIVE
            }
        };
        Router::new()
            .route(PROTECTED_ITEM, get(handler.clone()).post(handler.clone()))
            .route(OPEN_ITEM, get(handler.clone()).post(handler))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
}

fn door(state: &FrontDoorState, probe: &'static Probe) -> FrontDoor {
    let table = RouteTable::new(&[probe], &BTreeMap::new(), state);
    FrontDoor::new(state.clone(), table)
}

fn request(path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    let mut headers = header_map(pairs);
    headers.insert("host", HeaderValue::from_static(HOST));
    *request.headers_mut() = headers;
    request
}

/// The status the door answered and its refusal code, or the plain body.
async fn send(door: &FrontDoor, request: Request<Body>) -> (u16, String) {
    let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let code = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or(body);
    (status, code)
}

/// The admitted caller's class, `unauthenticated`, or a refusal's status and code.
fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(caller) => format!("{:?}", caller.class()),
        Admission::Unauthenticated => "unauthenticated".to_owned(),
        Admission::Rejected(refusal) => format!(
            "rejected {} {}",
            refusal.status.as_u16(),
            refusal.code.unwrap_or("-")
        ),
    }
}

#[tokio::test]
async fn each_verified_credential_stamps_only_its_own_set_on_the_backend_request() {
    let (backend, seen) = recording_backend().await;
    let caller = InternalCaller::new(state(backend));
    let agent_bearer = "Bearer gobby-agent-v1.eyJraW5kIjoiYWdlbnQifQ.c2ln";
    let session_bearer = "Bearer gobby-agent-v1.eyJraW5kIjoic2Vzc2lvbiJ9.c2ln";
    let agent_bound = [
        ("x-gobby-agent-run-id", "run-1"),
        ("x-gobby-project-id", "proj-a"),
        ("x-gobby-session-id", "sess-1"),
    ];
    let session_bound = [
        ("x-gobby-caller-project-id", "proj-a"),
        ("x-gobby-session-id", "sess-1"),
    ];
    let bearer = |authorization: &str, bound: &[(&str, &str)]| VerifiedCredential::Bearer {
        authorization: HeaderValue::from_str(authorization).expect("a bearer value"),
        bound: header_map(bound),
    };
    let browser = Caller::Browser {
        user_id: "user-1".into(),
    };
    let agent_stamp: Vec<(&str, &str)> = agent_bound
        .iter()
        .copied()
        .chain([("authorization", agent_bearer)])
        .collect();
    let session_stamp: Vec<(&str, &str)> = session_bound
        .iter()
        .copied()
        .chain([("authorization", session_bearer)])
        .collect();
    let cookie_a = "gobby_session=tok-a".to_owned();
    let rows = vec![
        (
            "api key",
            api_key_caller(),
            VerifiedCredential::ApiKey(key_identity()),
            API_KEY_STAMP.to_vec(),
        ),
        (
            "class A cookie",
            browser,
            VerifiedCredential::BrowserCookie("tok-a".into()),
            vec![("cookie", cookie_a.as_str())],
        ),
        (
            "agent token",
            agent_caller("agent", Some("run-1")),
            bearer(agent_bearer, &agent_bound),
            agent_stamp,
        ),
        (
            "session token",
            agent_caller("session", None),
            bearer(session_bearer, &session_bound),
            session_stamp,
        ),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, admitted, credential, stamp) in rows {
        let parts = inbound(&[], Some(Admission::Admitted(admitted)), Some(credential));
        let outcome = forwarded(&caller, &parts).await;
        actual.push((label, outcome, take_received(&seen)));
        expected.push((label, answered(), vec![expected_received(&stamp)]));
    }

    assert_eq!(actual, expected);
}

/// Reads one chunked HTTP/1.1 message, through its trailer section.
async fn read_chunked_message(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&buffer);
        if let Some(last_chunk) = text.find("\r\n0\r\n")
            && text[last_chunk + 3..].contains("\r\n\r\n")
        {
            return text.into_owned();
        }
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).await.expect("read message");
        assert_ne!(read, 0, "closed mid-message: {text}");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// The trailer fields of a chunked message, lowercased, in the order sent.
fn trailer_fields(message: &str) -> Vec<String> {
    let last_chunk = message.find("\r\n0\r\n").expect("last chunk");
    message[last_chunk + 5..]
        .split("\r\n")
        .filter(|line| !line.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

#[tokio::test]
async fn a_field_named_in_connection_is_stripped_from_the_outbound_trailers() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let backend = listener.local_addr().expect("stub backend address");
    let (seen_tx, seen_rx) = oneshot::channel::<String>();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let request = read_chunked_message(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\n\r\nbackend")
            .await
            .expect("write response");
        let _ = seen_tx.send(request);
    });
    let caller = InternalCaller::new(state(backend));
    let parts = inbound(
        &[],
        Some(Admission::Admitted(api_key_caller())),
        Some(VerifiedCredential::ApiKey(key_identity())),
    );
    let mut trailers = HeaderMap::new();
    trailers.insert("x-private", HeaderValue::from_static("secret"));
    trailers.insert("x-kept", HeaderValue::from_static("yes"));
    let frames = vec![
        Ok::<_, Infallible>(Frame::data(Bytes::from_static(OUT_BODY.as_bytes()))),
        Ok(Frame::trailers(trailers)),
    ];
    // A streamed body has no exact length, so it goes out chunked and its trailers are sent.
    let outbound = OutboundRequest {
        method: Method::POST,
        path: OUT_PATH.into(),
        query: None,
        headers: header_map(&[
            ("connection", "x-private"),
            ("trailer", "x-private, x-kept"),
        ]),
        body: Body::new(StreamBody::new(futures_util::stream::iter(frames))),
    };

    let response = caller.forward(&parts, outbound).await;
    let status = response.map(|response| response.status().as_u16());
    let request = tokio::time::timeout(std::time::Duration::from_secs(10), seen_rx)
        .await
        .expect("backend capture timed out")
        .expect("backend capture");

    assert_eq!(
        (status, trailer_fields(&request)),
        (Ok(200), vec!["x-kept: yes".to_owned()]),
        "{request}"
    );
}

#[tokio::test]
async fn a_class_b_credential_is_refused_outbound_under_either_owner() {
    let (backend, seen) = recording_backend().await;
    let class_b = format!("{BROWSER_COOKIE_PREFIX}e30.c2ln");
    let confined = Caller::BrowserConfined(admission::Confinement {
        user_id: "user-1".into(),
        project_id: "proj-a".into(),
        session_id: Some("sess-1".into()),
        run_id: None,
        expires_at: 1_800_000_000,
    });
    let rows = vec![
        ("python owner", state(backend)),
        ("native owner", native_owner_state(backend)),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, owner_state) in rows {
        let caller = InternalCaller::new(owner_state);
        let parts = inbound(
            &[],
            Some(Admission::Admitted(confined.clone())),
            Some(VerifiedCredential::BrowserConfinedCookie(class_b.clone())),
        );
        actual.push((label, forwarded(&caller, &parts).await));
        expected.push((label, Err(InternalCallError::ConfinedUnsupported)));
    }

    assert_eq!(actual, expected);
    assert_eq!(take_received(&seen), Vec::new());
}

#[tokio::test]
async fn an_internal_call_without_a_verified_credential_is_unbound() {
    let (backend, seen) = recording_backend().await;
    let caller = InternalCaller::new(state(backend));
    // Headers on the inbound parts never stand in for a verified credential.
    let headers: Vec<(&str, &str)> = API_KEY_STAMP
        .iter()
        .copied()
        .chain([("authorization", "Bearer gobby-agent-v1.e30.c2ln")])
        .chain([("cookie", "gobby_session=tok-a")])
        .collect();
    let rows = vec![
        ("parts built by hand", None),
        (
            "an admitted api key",
            Some(Admission::Admitted(api_key_caller())),
        ),
        (
            "an admitted browser",
            Some(Admission::Admitted(Caller::Browser {
                user_id: "user-1".into(),
            })),
        ),
        (
            "an internal caller acting for an api key",
            Some(Admission::Admitted(Caller::Internal {
                family: "internal_probe",
                on_behalf: Some(Box::new(api_key_caller())),
            })),
        ),
        (
            "daemon-owned execution with no launcher",
            Some(Admission::Admitted(Caller::daemon_owned(
                None,
                None,
                Some("pe-1".into()),
            ))),
        ),
        (
            "daemon-owned execution launched by an api key",
            Some(Admission::Admitted(Caller::daemon_owned(
                Some(&api_key_caller()),
                None,
                Some("pe-1".into()),
            ))),
        ),
        ("unauthenticated", Some(Admission::Unauthenticated)),
        (
            "rejected",
            Some(Admission::Rejected(Refusal::new(
                axum::http::StatusCode::UNAUTHORIZED,
                Some("missing_auth"),
            ))),
        ),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, admitted) in rows {
        let parts = inbound(&headers, admitted, None);
        actual.push((label, forwarded(&caller, &parts).await));
        expected.push((label, Err(InternalCallError::Unbound)));
    }

    assert_eq!(actual, expected);
    assert_eq!(take_received(&seen), Vec::new());
}

#[tokio::test]
async fn daemon_owned_execution_is_refused_outbound_before_the_backend() {
    let (backend, seen) = recording_backend().await;
    let caller = InternalCaller::new(state(backend));
    let launcher = api_key_caller();
    // A daemon-owned caller with no verified credential is unbound like any other; these
    // rows carry one, so only the daemon-owned refusal stands between them and the backend.
    let rows = vec![
        (
            "unbound launcher",
            Caller::daemon_owned(None, None, Some("pe-1".into())),
        ),
        (
            "bound launcher",
            Caller::daemon_owned(Some(&launcher), None, Some("pe-1".into())),
        ),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, daemon_owned) in rows {
        let parts = inbound(
            &[],
            Some(Admission::Admitted(daemon_owned)),
            Some(VerifiedCredential::ApiKey(key_identity())),
        );
        actual.push((label, forwarded(&caller, &parts).await));
        expected.push((label, Err(InternalCallError::DaemonOwnedUnsupported)));
    }

    assert_eq!(actual, expected);
    assert_eq!(take_received(&seen), Vec::new());
}

#[tokio::test]
async fn headers_rewritten_after_admission_do_not_change_the_internal_callers_principal() {
    let (backend, seen) = recording_backend().await;
    let state = state(backend);
    let probe = Probe::leak();
    let door = door(&state, probe);
    let caller = InternalCaller::new(state.clone());
    let key = format!("Bearer {}", api_key_format::generate());

    let answer = send(&door, request(PROTECTED_ITEM, &[("authorization", &key)])).await;
    let mut seen_parts = probe.take_seen();
    assert_eq!(answer, (200, NATIVE.to_owned()));
    assert_eq!(seen_parts.len(), 1);
    let mut parts = seen_parts.remove(0);
    let other = format!("Bearer {}", api_key_format::generate());
    let rewritten: Vec<(&str, &str)> = FORGED
        .iter()
        .copied()
        .filter(|(name, _)| *name != "authorization")
        .chain([("authorization", other.as_str())])
        .chain(SELECTORS.iter().copied())
        .collect();
    parts.headers = header_map(&rewritten);

    let outcome = forwarded(&caller, &parts).await;

    assert_eq!(summary(admission::of(&parts)), "ApiKey");
    assert_eq!(
        (outcome, take_received(&seen)),
        (answered(), vec![expected_received(&API_KEY_STAMP)])
    );
}

#[tokio::test]
async fn no_request_header_yields_an_internal_or_daemon_owned_caller() {
    let (backend, seen) = recording_backend().await;
    let state = state(backend);
    let probe = Probe::leak();
    let door = door(&state, probe);
    let caller = InternalCaller::new(state.clone());
    let key = format!("Bearer {}", api_key_format::generate());
    let forged_with_key: Vec<(&str, &str)> = FORGED
        .iter()
        .copied()
        .filter(|(name, _)| !matches!(*name, "authorization" | "cookie"))
        .chain([("authorization", key.as_str())])
        .collect();
    let forged_all: Vec<(&str, &str)> = FORGED
        .iter()
        .copied()
        .filter(|(name, _)| *name != "authorization")
        .chain(SELECTORS.iter().copied())
        .collect();
    let forged_all_with_key: Vec<(&str, &str)> = forged_all
        .iter()
        .copied()
        .filter(|(name, _)| *name != "cookie")
        .chain([("authorization", key.as_str())])
        .collect();
    let rows = vec![
        (
            "an api key beside every forged identity header",
            PROTECTED_ITEM,
            forged_with_key,
        ),
        (
            "every forged header on a protected path",
            PROTECTED_ITEM,
            forged_all.clone(),
        ),
        (
            "every forged header outside the protected prefixes",
            OPEN_ITEM,
            forged_all,
        ),
        (
            "an api key beside every forged header and selector",
            PROTECTED_ITEM,
            forged_all_with_key,
        ),
    ];

    let mut actual = Vec::new();
    for (label, path, headers) in rows {
        let answer = send(&door, request(path, &headers)).await;
        let mut handled = Vec::new();
        for parts in probe.take_seen() {
            let class = summary(admission::of(&parts));
            let outcome = forwarded(&caller, &parts).await;
            handled.push((class, outcome, take_received(&seen)));
        }
        actual.push((label, answer, handled));
    }

    let served = (200, NATIVE.to_owned());
    assert_eq!(
        actual,
        vec![
            (
                "an api key beside every forged identity header",
                served.clone(),
                vec![(
                    "ApiKey".to_owned(),
                    answered(),
                    vec![expected_received(&API_KEY_STAMP)],
                )],
            ),
            (
                // The door has no class A verifier, so the forged cookie is a lookup that
                // cannot be made.
                "every forged header on a protected path",
                (503, "key_resolver_unavailable".to_owned()),
                vec![],
            ),
            (
                "every forged header outside the protected prefixes",
                served,
                vec![(
                    "unauthenticated".to_owned(),
                    Err(InternalCallError::Unbound),
                    vec![],
                )],
            ),
            (
                "an api key beside every forged header and selector",
                (403, "session_requires_bound_credential".to_owned()),
                vec![],
            ),
        ]
    );
}
