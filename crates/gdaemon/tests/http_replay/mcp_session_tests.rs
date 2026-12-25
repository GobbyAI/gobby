//! Driver tests for MCP cases over the streamable HTTP transport.
//!
//! A case whose invocation transport is `http` is observed the way the Python recorder sends it
//! (`send_mcp_http` in `tests/contracts/recorder_v3.py`): three POSTs to `/mcp` carrying
//! `initialize`, `notifications/initialized` and `tools/call`, every one accepting JSON and event
//! streams, and the later two carrying the session id the backend issued and the protocol version
//! its InitializeResult negotiated. The observation is the JSON-RPC message whose id is the call's,
//! read from a JSON body or from the `data:` lines of an event stream. A `stdio` case is observed
//! through the gmcp driver over stdio, and refused as unsupported with no gmcp driver; `run_leg`
//! and `run_differential` take only the `http` transport of an MCP case.
//!
//! The session backend here keeps every request it read, so each test asserts a value only the
//! session transport produces: the three paths and bodies, the session headers, and the call
//! message from a reply that also carries another message.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::routing::post;
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::routes::FAMILIES;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::body_placeholders::contract_body_placeholders;
use super::corpus::{Case, Kind};
use super::differential::{
    DifferentialError, Extras, FailingAccept, Verdict, run_differential, run_leg,
    spawn_listener_target,
};
use super::large_body::{LARGE_BODY_BYTES, expand, placeholder};
use super::{
    DriverError, Replay, Transports, classify, expanded, mcp_session, no_waivers, observe,
    open_window, v3_case,
};
#[cfg(unix)]
use crate::common::gw2_harness::{GatewayHarness, HarnessOptions};
#[cfg(unix)]
use crate::mcp_gw2_stdio::unbound_answer;

/// The session id the backend issues in its `initialize` answer.
const SESSION_ID: &str = "session-under-test";

/// The protocol version the backend's InitializeResult negotiates. It differs from the version the
/// recorder requests, so a header carrying it can only have come from the result.
const NEGOTIATED_PROTOCOL: &str = "2025-03-26";

/// The `Accept` value the recorder sends on every message.
const ACCEPT_BOTH: &str = "application/json, text/event-stream";

/// The recorded case sent over the streamable HTTP transport.
const HTTP_CASE: &str = "mcp_http_gobby_list_tools.json";

/// The recorded case sent over stdio.
const STDIO_CASE: &str = "mcp_stdio_gobby_list_tools.json";

/// One request the session backend read.
#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
    /// The body bytes as read, before parsing.
    raw: Vec<u8>,
}

type Log = Arc<Mutex<Vec<Received>>>;

/// How the backend frames its `tools/call` answer.
#[derive(Debug, Clone, Copy)]
enum Framing {
    Json,
    EventStream,
}

/// The status, headers and body the session backend answers one message with. `initialize` is
/// answered as an event stream with the session id; the `initialized` notification with 202;
/// `tools/call` with `call_reply` in `framing`, after another message when it is an event stream.
/// Any other request (the REST tool path) gets a JSON body that names no session.
fn session_answer(
    message: &Value,
    call_reply: &Value,
    framing: Framing,
) -> (u16, Vec<(&'static str, String)>, String) {
    let event_stream = |messages: &[&Value]| {
        messages
            .iter()
            .map(|message| format!("event: message\ndata: {message}\n\n"))
            .collect::<String>()
    };
    match message["method"].as_str() {
        Some("initialize") => {
            let result = json!({
                "jsonrpc": "2.0",
                "id": message["id"].clone(),
                "result": {
                    "protocolVersion": NEGOTIATED_PROTOCOL,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "session-backend", "version": "1"},
                },
            });
            (
                200,
                vec![
                    ("content-type", "text/event-stream".to_owned()),
                    ("mcp-session-id", SESSION_ID.to_owned()),
                ],
                event_stream(&[&result]),
            )
        }
        Some("notifications/initialized") => (202, Vec::new(), String::new()),
        Some("tools/call") => match framing {
            Framing::Json => (
                200,
                vec![("content-type", "application/json".to_owned())],
                call_reply.to_string(),
            ),
            Framing::EventStream => {
                let progress = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "info", "data": "working"},
                });
                (
                    200,
                    vec![("content-type", "text/event-stream".to_owned())],
                    event_stream(&[&progress, call_reply]),
                )
            }
        },
        _ => (
            200,
            vec![("content-type", "application/json".to_owned())],
            json!({"answered_by": "rest-path"}).to_string(),
        ),
    }
}

/// A session backend: it keeps every request it read and answers it with [`session_answer`].
async fn session_backend(call_reply: Value, framing: Framing) -> (SocketAddr, Log, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the session backend");
    let addr = listener.local_addr().expect("session backend addr");
    let log = Log::default();
    let kept = log.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (kept, call_reply) = (kept.clone(), call_reply.clone());
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let (kept, call_reply) = (kept.clone(), call_reply.clone());
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        kept.lock().expect("session log").push(Received {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_owned(),
                            headers: parts
                                .headers
                                .iter()
                                .filter_map(|(name, value)| {
                                    Some((
                                        name.as_str().to_owned(),
                                        value.to_str().ok()?.to_owned(),
                                    ))
                                })
                                .collect(),
                            body: message.clone(),
                            raw: bytes.to_vec(),
                        });
                        let (status, headers, text) =
                            session_answer(&message, &call_reply, framing);
                        let mut response = Response::builder().status(status);
                        for (name, value) in headers {
                            response = response.header(name, value);
                        }
                        Ok::<_, Infallible>(
                            response
                                .body(Full::new(Bytes::from(text)))
                                .expect("session backend response"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, log, task)
}

/// The messages the Python recorder sends for `invocation`, in order.
fn recorder_messages(invocation: &Value) -> Vec<Value> {
    vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "gobby-contract-recorder", "version": "1"},
            },
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": invocation["tool"].clone(),
                "arguments": invocation["arguments"].clone(),
            },
        }),
    ]
}

/// A call answer no recording holds.
fn session_reply() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {"content": [{"type": "text", "text": "answered-by-the-session"}]},
    })
}

/// A synthetic MCP case of `family` over `transport`, whose recorded answer is [`session_reply`].
fn synthetic_case(name: &str, family: &str, kind: Kind, transport: &str) -> Case {
    Case {
        name: name.to_owned(),
        schema_version: 3,
        kind,
        family: family.to_owned(),
        backend: "up".to_owned(),
        target: "front_door".to_owned(),
        ledger_key: Some("MCP HTTP probe:echo".to_owned()),
        request: None,
        invocation: Some(json!({
            "transport": transport,
            "server": "probe",
            "tool": "echo",
            "arguments": {"text": "hello"},
        })),
        response: Some(session_reply()),
        cli_seed: Vec::new(),
        db_delta: Vec::new(),
        side_effects: Vec::new(),
        cors_headers: false,
        platform_http: false,
        normalizers: Map::new(),
        b64json_answers: Vec::new(),
        mask: json!([]),
        waiver: None,
        native_response: None,
    }
}

/// Observe the recorded HTTP case against a session backend answering `call_reply`, and return the
/// observation with every request the backend read.
async fn observe_http_case(
    call_reply: Value,
    framing: Framing,
) -> (Result<super::Observation, DriverError>, Vec<Received>) {
    let (_, case) = v3_case(HTTP_CASE);
    let (backend, log, task) = session_backend(call_reply, framing).await;
    let mut transports = Transports::recorded();
    transports.http_backend = Some(backend);
    let home = tempfile::tempdir().expect("home");
    let observed = observe(&case, home.path(), &open_window(), &transports).await;
    task.abort();
    let received = log.lock().expect("session log").clone();
    (observed, received)
}

#[tokio::test]
async fn an_http_mcp_case_posts_three_messages_to_mcp() {
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    let sent: Vec<(String, String)> = received
        .iter()
        .map(|request| (request.method.clone(), request.path.clone()))
        .collect();
    assert_eq!(
        sent,
        vec![("POST".to_owned(), "/mcp".to_owned()); 3],
        "an http MCP case is three POSTs to /mcp"
    );
}

#[tokio::test]
async fn the_three_messages_are_the_recorder_messages_for_the_invocation() {
    let (_, case) = v3_case(HTTP_CASE);
    let invocation = case.invocation.clone().expect("an invocation");
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    let bodies: Vec<Value> = received
        .iter()
        .map(|request| request.body.clone())
        .collect();
    assert_eq!(
        bodies,
        recorder_messages(&invocation),
        "the bodies are initialize, notifications/initialized and tools/call as the recorder sends them"
    );
}

#[tokio::test]
async fn the_later_messages_carry_the_issued_session_id_and_the_negotiated_protocol() {
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    let session_headers: Vec<(Option<String>, Option<String>)> = received
        .iter()
        .map(|request| {
            (
                request.headers.get("mcp-session-id").cloned(),
                request.headers.get("mcp-protocol-version").cloned(),
            )
        })
        .collect();
    let issued = (
        Some(SESSION_ID.to_owned()),
        Some(NEGOTIATED_PROTOCOL.to_owned()),
    );
    assert_eq!(
        session_headers,
        vec![(None, None), issued.clone(), issued],
        "initialize carries no session headers; the later two carry the issued id and the negotiated version"
    );
}

#[tokio::test]
async fn every_message_accepts_json_and_event_streams_and_is_sent_as_json() {
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    let content: Vec<(Option<String>, Option<String>)> = received
        .iter()
        .map(|request| {
            (
                request.headers.get("accept").cloned(),
                request.headers.get("content-type").cloned(),
            )
        })
        .collect();
    let expected = (
        Some(ACCEPT_BOTH.to_owned()),
        Some("application/json".to_owned()),
    );
    assert_eq!(
        content,
        vec![expected; 3],
        "each message accepts JSON and event streams and carries a JSON body"
    );
}

#[tokio::test]
async fn an_event_stream_call_reply_is_observed_as_the_call_message() {
    let (observed, _) = observe_http_case(session_reply(), Framing::EventStream).await;
    assert!(
        matches!(&observed, Ok(observation) if observation.response == session_reply()),
        "the observation is the event stream's message with the call id: {observed:?}"
    );
}

#[tokio::test]
async fn a_json_call_reply_is_observed_as_the_call_message() {
    let (observed, _) = observe_http_case(session_reply(), Framing::Json).await;
    assert!(
        matches!(&observed, Ok(observation) if observation.response == session_reply()),
        "the observation is the JSON body's call message: {observed:?}"
    );
}

#[tokio::test]
async fn the_recorded_http_case_matches_when_the_session_answers_its_recording() {
    let (_, case) = v3_case(HTTP_CASE);
    let window = open_window();
    let recording = expanded(case.response.clone().expect("a recording"), &window);
    let (observed, _) = observe_http_case(recording, Framing::EventStream).await;
    let replay = observed
        .as_ref()
        .map_err(|error| error.to_string())
        .and_then(|observed| {
            classify(&case, &no_waivers(), observed, &window).map_err(|error| error.to_string())
        });
    assert_eq!(
        replay,
        Ok(Replay::Match),
        "the session's answer to the recorded call replays as recorded"
    );
}

#[tokio::test]
async fn an_unbound_stdio_mcp_case_replays_without_daemon_discovery() {
    let (_, case) = v3_case(STDIO_CASE);
    let (target, trace) = super::mcp_stdio::stub_target(case.response.as_ref().expect("recording"))
        .await
        .expect("stdio daemon");
    let mut transports = Transports::recorded();
    transports.http_backend = Some(target.addr);
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &transports)
        .await
        .expect("observe local stdio refusal");
    target.stop().await.expect("stop stdio daemon");
    assert_eq!(trace.counts(), (0, 0));
    assert_eq!(
        observed.response["result"]["structuredContent"]["error_code"],
        "session_credential_unbound",
    );
    assert_eq!(
        classify(&case, &no_waivers(), &observed, &window).expect("classify local stdio refusal"),
        Replay::Match
    );
    for (pointer, replacement) in [
        ("/result/resultType", json!("complete")),
        ("/result/content/0/text", json!("different wire text")),
        ("/result/structuredContent/error", json!("different error")),
    ] {
        let mut changed = observed.clone();
        let (parent, field) = pointer.rsplit_once('/').expect("wire field pointer");
        let parent = changed.response.pointer_mut(parent).expect("wire parent");
        match parent {
            Value::Object(fields) => fields.insert(field.to_owned(), replacement),
            _ => panic!("{pointer} is not an object field"),
        };
        assert_eq!(
            classify(&case, &no_waivers(), &changed, &window).expect("classify wire drift"),
            Replay::Diff {
                pointer: format!("/response{pointer}"),
            },
        );
    }
}

#[test]
#[cfg(unix)]
fn a_stdio_mcp_case_replays_through_gmcp_and_sends_nothing_over_http() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions::default()));
    let gmcp = harness.gmcp_stdio();
    let (_, case) = v3_case(STDIO_CASE);
    let (_, without_driver) = v3_case("mux_stdio_list_mcp_servers.json");
    let recorded = case.response.clone().expect("a recording");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a test runtime");
    let (driven, refused, sent) = runtime.block_on(async {
        let (backend, log, task) = session_backend(session_reply(), Framing::Json).await;
        let mut transports = Transports::recorded();
        transports.http_backend = Some(backend);
        transports.gmcp = Some(gmcp.clone());
        let home = tempfile::tempdir().expect("home");
        let driven = observe(&case, home.path(), &open_window(), &transports).await;
        transports.gmcp = None;
        let refused = observe(&without_driver, home.path(), &open_window(), &transports).await;
        task.abort();
        let sent = log.lock().expect("session log").len();
        (driven, refused, sent)
    });
    drop(gmcp);
    Arc::try_unwrap(harness)
        .ok()
        .expect("one harness owner")
        .teardown();
    let driven = driven.expect("a stdio case is observed through gmcp");
    assert_eq!(
        driven.response,
        unbound_answer(&case.name, &recorded),
        "the observation is gmcp's whole stdio answer to the case's call"
    );
    assert!(
        matches!(
            &refused,
            Err(DriverError::Differential(DifferentialError::Unsupported { case: name, kind: Kind::Mcp }))
                if *name == without_driver.name
        ),
        "with no gmcp driver a stdio case is still refused as unsupported: {refused:?}"
    );
    assert_eq!(
        sent, 0,
        "a stdio case sends nothing over the HTTP session transport"
    );
}

#[tokio::test]
async fn a_proxy_leg_sends_an_http_mcp_case_through_a_session() {
    let case = synthetic_case("leg_over_a_session", "mcp", Kind::Mcp, "http");
    let (backend, log, task) = session_backend(session_reply(), Framing::EventStream).await;
    let home = tempfile::tempdir().expect("home");
    let leg = run_leg(
        &case,
        FAMILIES,
        RouteBackend::Proxy,
        backend,
        home.path(),
        Extras::default(),
    )
    .await;
    task.abort();
    assert!(
        matches!(&leg, Ok(observation) if observation.response == session_reply()),
        "the proxy leg observes the session's call message: {leg:?}"
    );
    let paths: Vec<String> = log
        .lock()
        .expect("session log")
        .iter()
        .map(|request| request.path.clone())
        .collect();
    assert_eq!(
        paths,
        vec!["/mcp".to_owned(); 3],
        "the proxy leg's three messages reach /mcp"
    );
}

#[tokio::test]
async fn run_differential_admits_the_http_and_stdio_mcp_transports() {
    let (target, _log, task) = session_backend(session_reply(), Framing::Json).await;
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let mut outcomes = Vec::new();
    for (kind, transport) in [
        (Kind::Mcp, "http"),
        (Kind::Mcp, "rest"),
        (Kind::Ws, "http"),
        (Kind::Cli, "http"),
    ] {
        let case = synthetic_case(&format!("admitted_{transport}"), "mcp", kind, transport);
        let verdict = run_differential(
            &case,
            FAMILIES,
            target,
            home.path(),
            &window,
            Extras::default(),
            Extras::default(),
        )
        .await;
        let outcome = match verdict {
            Ok(verdict) => verdict.outcome().to_owned(),
            Err(DifferentialError::Unsupported { kind, .. }) => format!("unsupported {kind:?}"),
            Err(error) => format!("error {error}"),
        };
        outcomes.push(outcome);
    }
    task.abort();
    assert_eq!(
        outcomes,
        vec![
            "no-native-backend",
            "unsupported Mcp",
            "unsupported Ws",
            "unsupported Cli",
        ],
        "HTTP MCP receives a verdict and invalid transports and kinds stay unsupported"
    );
    let (_, case) = v3_case(STDIO_CASE);
    let (target, trace) = super::mcp_stdio::stub_target(case.response.as_ref().expect("recording"))
        .await
        .expect("stdio daemon");
    let verdict = run_differential(
        &case,
        FAMILIES,
        target.addr,
        home.path(),
        &window,
        Extras::default(),
        Extras::default(),
    )
    .await
    .expect("stdio recording comparison");
    target.stop().await.expect("stop stdio daemon");
    assert_eq!(trace.counts(), (0, 0));
    assert_eq!(verdict.outcome(), "match");
}

/// A test-only family serving `/mcp` natively with the session backend's answers.
struct SessionProbe;

async fn native_session(body: Bytes) -> Response<Body> {
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, answer_headers, text) =
        session_answer(&message, &session_reply(), Framing::EventStream);
    let mut response = Response::builder().status(status);
    for (name, value) in answer_headers {
        response = response.header(name, value);
    }
    response
        .body(Body::from(text))
        .expect("native session response")
}

impl RouteFamily<FrontDoorState> for SessionProbe {
    fn name(&self) -> &'static str {
        "session_probe"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/mcp"]
    }
    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route("/mcp", post(native_session))
    }
}

static SESSION_PROBE: SessionProbe = SessionProbe;

#[tokio::test]
async fn run_differential_matches_a_native_session_against_the_proxied_session() {
    let case = synthetic_case("native_session", "session_probe", Kind::Mcp, "http");
    let (target, log, task) = session_backend(session_reply(), Framing::EventStream).await;
    let home = tempfile::tempdir().expect("home");
    let verdict = run_differential(
        &case,
        &[&SESSION_PROBE],
        target,
        home.path(),
        &open_window(),
        Extras::default(),
        Extras::default(),
    )
    .await;
    task.abort();
    assert!(
        matches!(&verdict, Ok(Verdict::Match)),
        "the native session answers as the proxied one does: {verdict:?}"
    );
    assert_eq!(
        log.lock().expect("session log").len(),
        3,
        "only the proxied leg's three messages reach the proxy target"
    );
}

/// The `authorization` value of every message each request in `received` carried.
fn authorizations(received: &[Received]) -> Vec<Option<String>> {
    received
        .iter()
        .map(|request| request.headers.get("authorization").cloned())
        .collect()
}

/// The resolved identity each request in `received` carried past the front door.
fn identities(received: &[Received]) -> Vec<[Option<String>; 3]> {
    received
        .iter()
        .map(|request| {
            ["x-gobby-user-id", "x-gobby-machine-id", "x-gobby-key-id"]
                .map(|name| request.headers.get(name).cloned())
        })
        .collect()
}

/// The identity the driver's listeners resolve the replay key to.
fn replay_identity() -> [Option<String>; 3] {
    [
        mcp_session::REPLAY_USER_ID,
        mcp_session::REPLAY_MACHINE_ID,
        mcp_session::REPLAY_KEY_ID,
    ]
    .map(|value| Some(value.to_owned()))
}

#[tokio::test]
async fn every_message_carries_the_replay_key_as_its_bearer_credential() {
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    assert_eq!(
        authorizations(&received),
        vec![Some(mcp_session::replay_bearer()); 3],
        "each message carries the bearer credential, as the recorder's carry its bootstrap key"
    );
}

#[tokio::test]
async fn the_front_door_admits_every_message_as_the_resolved_api_key() {
    let (_, received) = observe_http_case(session_reply(), Framing::EventStream).await;
    assert_eq!(
        identities(&received),
        vec![replay_identity(); 3],
        "the front door resolves the bearer key and forwards its identity on every message"
    );
}

#[tokio::test]
async fn a_proxy_leg_admits_every_message_as_the_resolved_api_key() {
    let case = synthetic_case("leg_admission", "mcp", Kind::Mcp, "http");
    let (backend, log, task) = session_backend(session_reply(), Framing::EventStream).await;
    let home = tempfile::tempdir().expect("home");
    let leg = run_leg(
        &case,
        FAMILIES,
        RouteBackend::Proxy,
        backend,
        home.path(),
        Extras::default(),
    )
    .await;
    task.abort();
    assert!(leg.is_ok(), "the proxy leg observes the session: {leg:?}");
    let received = log.lock().expect("session log").clone();
    assert_eq!(
        (authorizations(&received), identities(&received)),
        (
            vec![Some(mcp_session::replay_bearer()); 3],
            vec![replay_identity(); 3]
        ),
        "a differential leg sends the bearer key and is admitted as its resolved identity"
    );
}

#[tokio::test]
async fn a_serve_error_in_the_session_stub_fails_the_observation() {
    let (_, case) = v3_case(HTTP_CASE);
    let home = tempfile::tempdir().expect("home");
    let observed =
        mcp_session::observe_through_stub(&case, home.path(), &open_window(), None, |_| async {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind the failing stub");
            spawn_listener_target(listener, |stream| async move {
                drop(stream);
                Err(std::io::Error::other("injected stub serve error"))
            })
        })
        .await;
    assert!(
        matches!(&observed, Err(DriverError::Io(error)) if error.to_string() == "injected stub serve error"),
        "the stub's serve error fails the observation: {observed:?}"
    );
}

#[tokio::test]
async fn an_accept_error_in_the_session_stub_fails_the_observation() {
    let (_, case) = v3_case(HTTP_CASE);
    let home = tempfile::tempdir().expect("home");
    let observed = mcp_session::observe_through_stub(
        &case,
        home.path(),
        &open_window(),
        None,
        |call_reply| async move {
            let failing = FailingAccept(Some(std::io::Error::other("injected stub accept error")));
            let stub = mcp_session::session_stub_on(failing, call_reply);
            // The accept fails before the session starts, so stopping the stub reports it.
            stub.accept_ended().await;
            stub
        },
    )
    .await;
    assert!(
        matches!(&observed, Err(DriverError::Io(error)) if error.to_string() == "injected stub accept error"),
        "the stub's accept error fails the observation: {observed:?}"
    );
}

#[tokio::test]
async fn the_session_stub_refuses_a_message_without_the_replay_key() {
    let initialize = recorder_messages(&json!({"tool": "echo", "arguments": {}}))[0].clone();
    let bearer = mcp_session::replay_bearer();
    let statuses = [
        None,
        Some("Bearer gobby_not-the-replay-key"),
        Some(bearer.as_str()),
    ]
    .map(|authorization| {
        mcp_session::stub_answer(&initialize, authorization, None, &session_reply())
            .status()
            .as_u16()
    });
    assert_eq!(
        statuses,
        [401, 401, 200],
        "the stub answers initialize only for the replay key's bearer credential"
    );
}

/// The answer pointer the base64url-JSON MCP case declares.
const B64_ANSWER_POINTER: &str = "/response/result/structuredContent/next";
/// The answer pointer the base64url-JSON MCP case masks and leaves undeclared.
const B64_UNDECLARED_POINTER: &str = "/response/result/structuredContent/note";

/// The shared base64url-JSON vector `id` (`tests/contracts/b64json_vectors.json`).
fn b64json_vector(id: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/b64json_vectors.json");
    let file: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json");
    file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .find(|vector| vector["id"] == id)
        .cloned()
        .expect("the vector is present")
}

/// A call answer carrying `next` and `note` as structured content.
fn b64json_reply(next: &Value, note: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "content": [{"type": "text", "text": "answered-by-the-session"}],
            "structuredContent": {"next": next.clone(), "note": note.clone()},
        },
    })
}

/// A synthetic http MCP case whose call sends `cursor` as a placeholder and whose recorded answer
/// holds `next` (declared) and `note` (masked, undeclared) as placeholders.
fn b64json_case(cursor: &Value, next: &Value, note: &Value) -> Case {
    let mut case = synthetic_case("mcp_http_b64json_probe", "mcp", Kind::Mcp, "http");
    if let Some(invocation) = case.invocation.as_mut() {
        invocation["arguments"]["cursor"] = cursor.clone();
    }
    case.response = Some(b64json_reply(next, note));
    case.b64json_answers = vec![B64_ANSWER_POINTER.to_owned()];
    case.mask = json!([B64_UNDECLARED_POINTER]);
    case
}

#[tokio::test]
async fn a_b64json_mcp_case_sends_the_encoded_value_and_observes_its_clear_form() {
    // The backend answers the encoded value, so the observation holds the clear form only if the
    // MCP path contracts the declared answer as the REST path does.
    let sent_vector = b64json_vector("RT_PREFIX");
    let answer_vector = b64json_vector("RT_CURSOR");
    let note = json!("synthetic note");
    let case = b64json_case(
        &sent_vector["placeholder"],
        &answer_vector["placeholder"],
        &note,
    );
    let window = open_window();
    let answered = b64json_reply(&answer_vector["encoded"], &note);
    let (backend, log, task) = session_backend(answered.clone(), Framing::EventStream).await;
    let mut transports = Transports::recorded();
    transports.http_backend = Some(backend);
    let home = tempfile::tempdir().expect("home");

    let observed = observe(&case, home.path(), &window, &transports).await;
    task.abort();
    let received = log.lock().expect("session log").clone();
    let call = received
        .iter()
        .find(|request| request.body["method"] == "tools/call")
        .map(|request| request.body["params"]["arguments"]["cursor"].clone());

    assert_eq!(
        call,
        Some(sent_vector["encoded"].clone()),
        "the tools/call message did not carry the encoded cursor"
    );
    let observed = observed.expect("observe");
    let pointers = [B64_ANSWER_POINTER.to_owned()];
    assert_eq!(
        observed.response,
        contract_body_placeholders(answered, &BTreeSet::new(), &pointers),
        "the MCP answer is not contracted as the REST path contracts it"
    );
    assert_eq!(
        observed.response["result"]["structuredContent"]["next"], answer_vector["placeholder"],
        "the observed answer is not its clear form"
    );
    let replay = classify(&case, &no_waivers(), &observed, &window);
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "the case replays: {replay:?}"
    );
}

#[tokio::test]
async fn a_b64json_mcp_case_self_replays_through_the_session_stub() {
    // The stub answers the recording with every placeholder expanded: the undeclared, masked note
    // is observed encoded, and the declared answer holds its clear form again.
    let sent_vector = b64json_vector("RT_PREFIX");
    let answer_vector = b64json_vector("RT_CURSOR");
    let undeclared = b64json_vector("RT_KEY_ORDER");
    let case = b64json_case(
        &sent_vector["placeholder"],
        &answer_vector["placeholder"],
        &undeclared["placeholder"],
    );
    let window = open_window();
    let home = tempfile::tempdir().expect("home");

    let observed = observe(&case, home.path(), &window, &Transports::recorded())
        .await
        .expect("observe");
    let replay = classify(&case, &no_waivers(), &observed, &window);

    assert_eq!(
        observed.response["result"]["structuredContent"]["note"], undeclared["encoded"],
        "the session stub did not answer the expanded recording"
    );
    assert_eq!(
        observed.response["result"]["structuredContent"]["next"], answer_vector["placeholder"],
        "the self-replayed answer is not its clear form"
    );
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "the case self-replays: {replay:?}"
    );
}

#[tokio::test]
async fn a_b64json_mcp_differential_leg_sends_the_encoded_value_and_observes_its_clear_form() {
    // A differential leg sends the invocation the case holds, so the session reads the encoded
    // cursor only if the leg expands the placeholder, and the leg observes the clear form only if
    // it contracts the declared answer as the self-replay does.
    let sent_vector = b64json_vector("RT_PREFIX");
    let answer_vector = b64json_vector("RT_CURSOR");
    let note = json!("synthetic note");
    let case = b64json_case(
        &sent_vector["placeholder"],
        &answer_vector["placeholder"],
        &note,
    );
    let answered = b64json_reply(&answer_vector["encoded"], &note);
    let (backend, log, task) = session_backend(answered.clone(), Framing::EventStream).await;
    let home = tempfile::tempdir().expect("home");

    let leg = run_leg(
        &case,
        FAMILIES,
        RouteBackend::Proxy,
        backend,
        home.path(),
        Extras::default(),
    )
    .await;
    task.abort();
    let received = log.lock().expect("session log").clone();
    let call = received
        .iter()
        .find(|request| request.body["method"] == "tools/call")
        .map(|request| request.body["params"]["arguments"]["cursor"].clone());

    assert_eq!(
        call,
        Some(sent_vector["encoded"].clone()),
        "the leg's tools/call message did not carry the encoded cursor"
    );
    let leg = leg.expect("the proxy leg");
    let pointers = [B64_ANSWER_POINTER.to_owned()];
    assert_eq!(
        leg.response,
        contract_body_placeholders(answered, &BTreeSet::new(), &pointers),
        "the leg's MCP answer is not contracted as the self-replay contracts it"
    );
    assert_eq!(
        leg.response["result"]["structuredContent"]["next"], answer_vector["placeholder"],
        "the leg's observed answer is not its clear form"
    );
}

/// A call answer echoing `text` as its text content.
fn echo_reply(text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {"content": [{"type": "text", "text": text}]},
    })
}

#[tokio::test]
async fn a_large_body_mcp_differential_leg_sends_the_generated_text_and_observes_its_placeholder() {
    // A differential leg sends the invocation the case holds, so the session reads the generated
    // text only if the leg expands the placeholder, and the leg observes the placeholder again
    // only if it contracts the echoed text as the self-replay does.
    let held = placeholder(LARGE_BODY_BYTES);
    let mut case = synthetic_case("mcp_http_large_body_probe", "mcp", Kind::Mcp, "http");
    let invocation = case.invocation.as_mut().expect("an invocation");
    invocation["arguments"]["text"] = Value::String(held.clone());
    let sent = serde_json::to_vec(&recorder_messages(&expand(invocation.clone()))[2])
        .expect("serialize the expanded call");
    case.response = Some(echo_reply(&held));
    let answered = expand(echo_reply(&held));
    let (backend, log, task) = session_backend(answered, Framing::EventStream).await;
    let home = tempfile::tempdir().expect("home");

    let leg = run_leg(
        &case,
        FAMILIES,
        RouteBackend::Proxy,
        backend,
        home.path(),
        Extras::default(),
    )
    .await;
    task.abort();
    let received = log.lock().expect("session log").clone();
    let call = received
        .iter()
        .find(|request| request.body["method"] == "tools/call")
        .map(|request| request.raw.clone());
    let shown = call
        .as_deref()
        .map(|bytes| String::from_utf8_lossy(&bytes[..bytes.len().min(160)]).into_owned());

    assert!(
        call.as_deref() == Some(sent.as_slice()),
        "the leg's tools/call message was {:?} bytes beginning {shown:?}; the expanded call is {} \
         bytes",
        call.as_ref().map(Vec::len),
        sent.len()
    );
    let leg = leg.expect("the proxy leg");
    let text = leg.response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        leg.response == echo_reply(&held),
        "the leg's observed text is {} characters, not its placeholder",
        text.len()
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn bound_stdio_discovery_replays_and_reports_a_response_mismatch() {
    let (_, mut case) = v3_case("mcp_stdio_gobby_list_tools_bound.json");
    let window = open_window();
    let home = tempfile::tempdir().expect("replay home");
    let transports = Transports::recorded();
    let observed = observe(&case, home.path(), &window, &transports)
        .await
        .expect("bound stdio discovery must be supported by the replay driver");

    assert_eq!(
        classify(&case, &no_waivers(), &observed, &window).expect("classify bound discovery"),
        Replay::Match,
    );
    let (target, trace) = super::mcp_stdio::stub_target(case.response.as_ref().expect("recording"))
        .await
        .expect("stdio daemon");
    case.response
        .as_mut()
        .expect("the fixture records a response")["result"]["structuredContent"] = json!(false);
    let verdict = run_differential(
        &case,
        FAMILIES,
        target.addr,
        home.path(),
        &window,
        Extras::default(),
        Extras::default(),
    )
    .await
    .expect("report stdio recording mismatch");
    target.stop().await.expect("stop stdio daemon");
    assert_eq!(trace.counts(), (1, 1));
    assert!(
        matches!(
            &verdict,
            super::differential::Verdict::Diff { pointer }
                if pointer == "/response/result/structuredContent"
        ),
        "{verdict:?}"
    );
}
