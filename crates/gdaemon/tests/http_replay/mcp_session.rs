//! The streamable HTTP transport of a kind:mcp case.
//!
//! A case whose invocation transport is `http` is sent as the Python recorder sends it
//! (`send_mcp_http` in `tests/contracts/recorder_v3.py`): `initialize`, then
//! `notifications/initialized`, then `tools/call`, each a POST to `/mcp` that accepts JSON and
//! event streams. The later two carry the session id the `initialize` answer issued and the
//! protocol version its result negotiated. The observation is the JSON-RPC message whose id is the
//! call's, read from a JSON body or from the `data:` lines of an event stream.
//!
//! The recorder sends its bootstrap key as a bearer credential on every message, whatever the
//! case's declared credential. The driver does the same with a replay key, and every listener it
//! starts for this transport resolves that key, so the front door admits the session as a
//! resolved API-key caller, the class the recorded daemon admitted. The self-replay target is a
//! session stub: it refuses a message without the replay key, issues a session id, refuses a later
//! message without it, and answers the call with the recording. Its accept and serve errors fail
//! the observation. The call's base64url-JSON and large-body placeholders are expanded before it
//! is sent and before the stub answers, and its declared answers are contracted, as an HTTP case's
//! are (`b64_json.rs`, `large_body.rs`). A differential leg expands the call's base64url-JSON
//! placeholders and contracts its declared answers the same way.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::compare::CompareLog;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::heartbeat::HeartbeatHost;
use gobby_daemon::serve::serve_doors;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::HeaderMap;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::common::{close_read_client, serve_http1};

use super::backend::{Backends, Door, Leg, Presents};
use super::corpus::{Case, Kind};
use super::differential::{
    Accept, DifferentialError, Extras, Observation, RecordedTarget, spawn_listener_target,
};
use super::normalize::Window;
use super::{
    DriverError, b64_json, expanded, large_body, recorded_response, self_db_delta,
    self_side_effects,
};

/// The longest one message may take to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The protocol version the recorder's `initialize` requests.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// The header that carries the session id.
const SESSION_HEADER: &str = "mcp-session-id";

/// The header that carries the negotiated protocol version.
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// The `Accept` value of every message.
const ACCEPT: &str = "application/json, text/event-stream";

/// The JSON-RPC id of `initialize`.
const INITIALIZE_ID: i64 = 1;

/// The JSON-RPC id of `tools/call`.
const CALL_ID: i64 = 2;

/// The session id the self-replay stub issues.
const STUB_SESSION_ID: &str = "replay-session";

/// The secret bytes of the replay key, the API key the driver presents in place of the
/// recorder's bootstrap key.
const REPLAY_KEY_SECRET: [u8; 32] = [0x5a; 32];

/// The identity a listener of this transport resolves the replay key to.
pub(super) const REPLAY_USER_ID: &str = "replay-user";
pub(super) const REPLAY_MACHINE_ID: &str = "replay-machine";
pub(super) const REPLAY_KEY_ID: &str = "replay-key";

/// The replay key.
pub(super) fn replay_key() -> String {
    api_key_format::encode(&REPLAY_KEY_SECRET)
}

/// The `authorization` value of every message: the replay key as a bearer credential.
pub(crate) fn replay_bearer() -> String {
    format!("Bearer {}", replay_key())
}

/// Resolves the replay key, and no other, to the replay identity.
struct ReplayKeyResolver {
    replay_hash: String,
}

impl KeyResolver for ReplayKeyResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((key_hash == self.replay_hash).then(|| KeyIdentity {
                user_id: REPLAY_USER_ID.to_owned(),
                machine_id: REPLAY_MACHINE_ID.to_owned(),
                key_id: REPLAY_KEY_ID.to_owned(),
            }))
        })
    }
}

/// The key resolver of a listener that admits the replay key.
pub(super) fn replay_resolver() -> Arc<dyn KeyResolver> {
    Arc::new(ReplayKeyResolver {
        replay_hash: api_key_format::hash(&replay_key()),
    })
}

/// A compare listener built from the families and family context of `door`, proxying to
/// `target`, built as the driver's other listeners are, whose authentication resolves the
/// replay key. Every session message carries the replay key, so a door presenting an agent
/// bearer is refused here: its bearer would never be sent.
async fn session_listener(
    door: &Door,
    backends: &Backends,
    target: SocketAddr,
    home: &Path,
) -> (SocketAddr, JoinHandle<()>) {
    assert!(
        !matches!(door.presents, Presents::Agent(_)),
        "a session door presents the replay key; an agent bearer is presented on an HTTP door"
    );
    let auth = Arc::new(
        AuthState::new(
            "driver-secret".into(),
            Some(replay_resolver()),
            Default::default(),
        )
        .expect("auth"),
    );
    let mut state = FrontDoorState::new(target, BackendState::Down, auth);
    if let Some(context) = &door.context {
        state.context = Arc::clone(context);
    }
    state.compare_log = Some(Arc::new(CompareLog::open(home).expect("compare log")));
    let table = RouteTable::new(&door.families, backends.routes(), &state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("listener addr");
    let front_door = FrontDoor::new(state, table);
    let task = tokio::spawn(async move {
        let doors = vec![(listener, front_door)];
        let _ = serve_doors(doors, None, HeartbeatHost::new(), std::future::pending()).await;
    });
    (addr, task)
}

/// A session listener built as `door` says, with no family backend override, proxying to
/// `target`: the door a caller drives with [`session_call`] itself. Dropping the task's handle
/// does not stop it; the caller aborts it.
pub(crate) async fn session_door(
    door: &Door,
    target: SocketAddr,
    home: &Path,
) -> (SocketAddr, JoinHandle<()>) {
    session_listener(door, &Backends::new([]), target, home).await
}

/// The invocation transport of a kind:mcp case, when it names one.
pub(crate) fn transport(case: &Case) -> Option<&str> {
    case.invocation.as_ref()?.get("transport")?.as_str()
}

/// Whether differential mode runs `case`: an HTTP case, or an MCP case over the http transport.
pub(super) fn differential_admits(case: &Case) -> bool {
    match case.kind {
        Kind::Http => true,
        Kind::Mcp => transport(case) == Some("http"),
        Kind::Ws | Kind::Cli => false,
    }
}

/// The refusal of a case the driver does not replay over its own transport.
pub(super) fn unsupported(case: &Case) -> DifferentialError {
    DifferentialError::Unsupported {
        case: case.name.clone(),
        kind: case.kind,
    }
}

/// One answer: its status, headers and whole body.
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
}

fn shape(detail: impl Into<String>) -> DifferentialError {
    DifferentialError::Shape(detail.into())
}

fn initialize_message() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": INITIALIZE_ID,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "gobby-contract-recorder", "version": "1"},
        },
    })
}

fn initialized_message() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

fn call_message(invocation: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": CALL_ID,
        "method": "tools/call",
        "params": {
            "name": invocation["tool"].clone(),
            "arguments": invocation["arguments"].clone(),
        },
    })
}

/// POST `message` to `/mcp` at `addr` over a fresh connection with `host` and `headers`, and
/// read the whole answer.
async fn post(
    addr: SocketAddr,
    host: &str,
    headers: &[(&str, &str)],
    message: &Value,
) -> Result<Reply, DifferentialError> {
    let body = serde_json::to_vec(message).expect("serialize an MCP message");
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", host)
        .header("connection", "close")
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| shape(format!("an MCP request did not build: {error}")))?;
    let exchange = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(DifferentialError::Io)?;
        let answered = {
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(&mut stream))
                    .await
                    .map_err(|error| shape(format!("the MCP handshake failed: {error}")))?;
            let read = async move {
                let response = sender.send_request(request).await?;
                let (parts, body) = response.into_parts();
                let body = body.collect().await?.to_bytes();
                Ok::<_, hyper::Error>((parts, body))
            };
            let (read, _) = tokio::join!(read, connection);
            read.map_err(|error| shape(format!("the MCP answer was not read: {error}")))?
        };
        close_read_client(&stream).map_err(DifferentialError::Io)?;
        let (parts, body) = answered;
        Ok(Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        })
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .map_err(|_| shape("the MCP message did not answer in time"))?
}

/// The JSON-RPC message with `id` from a JSON or event-stream answer.
fn rpc_message(reply: &Reply, id: i64) -> Result<Value, DifferentialError> {
    let content_type = reply
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let messages: Vec<Value> = if content_type.contains("text/event-stream") {
        String::from_utf8_lossy(&reply.body)
            .split(['\r', '\n'])
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| !data.is_empty())
            .map(|data| {
                serde_json::from_str(data)
                    .map_err(|error| shape(format!("an event-stream message is not JSON: {error}")))
            })
            .collect::<Result<_, _>>()?
    } else {
        vec![
            serde_json::from_slice(&reply.body)
                .map_err(|error| shape(format!("the MCP answer is not JSON: {error}")))?,
        ]
    };
    messages
        .into_iter()
        .find(|message| message.get("id").and_then(Value::as_f64) == Some(id as f64))
        .ok_or_else(|| {
            shape(format!(
                "no MCP reply with id {id} in a {} response",
                reply.status
            ))
        })
}

/// Run one `tools/call` of `invocation` through an initialized session at `addr`, and return the
/// call's JSON-RPC message, whatever its result or error. Every message carries the replay key as
/// its bearer credential, as the recorder's carry its bootstrap key, and `localhost` as its Host.
pub(crate) async fn session_call(
    addr: SocketAddr,
    invocation: &Value,
) -> Result<Value, DifferentialError> {
    session_call_as(addr, "localhost", invocation).await
}

/// [`session_call`] with `host` as the Host of every message.
pub(crate) async fn session_call_as(
    addr: SocketAddr,
    host: &str,
    invocation: &Value,
) -> Result<Value, DifferentialError> {
    let bearer = replay_bearer();
    let headers = [("authorization", bearer.as_str()), ("accept", ACCEPT)];
    let initialized = post(addr, host, &headers, &initialize_message()).await?;
    if initialized.status != 200 {
        return Err(shape(format!(
            "MCP initialize returned {}",
            initialized.status
        )));
    }
    let session = initialized
        .headers
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| shape("MCP initialize returned no session id"))?
        .to_owned();
    let result = rpc_message(&initialized, INITIALIZE_ID)?;
    let protocol = result["result"]["protocolVersion"]
        .as_str()
        .ok_or_else(|| shape("MCP initialize result has no protocol version"))?
        .to_owned();
    let session_headers = [
        ("authorization", bearer.as_str()),
        ("accept", ACCEPT),
        (SESSION_HEADER, session.as_str()),
        (PROTOCOL_HEADER, protocol.as_str()),
    ];
    let notified = post(addr, host, &session_headers, &initialized_message()).await?;
    if !matches!(notified.status, 200 | 202) {
        return Err(shape(format!(
            "MCP initialized notification returned {}",
            notified.status
        )));
    }
    let call = post(addr, host, &session_headers, &call_message(invocation)).await?;
    rpc_message(&call, CALL_ID)
}

/// One leg of a differential run of an MCP case: the session goes through a front door whose
/// family uses `backend`.
pub(super) async fn session_leg(
    case: &Case,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    backend: RouteBackend,
    target: SocketAddr,
    home: &Path,
    extras: Extras,
) -> Result<Observation, DifferentialError> {
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| shape(format!("{} has no invocation", case.name)))?;
    // A leg serves no recording, so only the invocation's placeholders expand.
    let (invocation, _) = b64_json::expanded_exchange(invocation, Value::Null)
        .map_err(|error| shape(format!("{}: {}", case.name, error.0)))?;
    let backends = Backends::new([(case.family.as_str(), backend)]);
    let (addr, listener) = session_listener(&Door::of(families), &backends, target, home).await;
    let _listener = Leg(vec![listener]);
    Ok(Observation {
        response: b64_json::contracted_response(
            session_call(addr, &invocation).await?,
            &case.b64json_answers,
        ),
        db_delta: extras.db_delta,
        side_effects: extras.side_effects,
    })
}

/// Observe an MCP case over the http transport in proxy mode: the session goes through a listener
/// built as `door` says, whose family is proxied to a session stub answering the recording (or to
/// a refused address for a `down` case), or to `backend` when one is given.
pub(super) async fn mcp_session_observe(
    case: &Case,
    home: &Path,
    window: &Window,
    backend: Option<SocketAddr>,
    door: &Door,
) -> Result<Observation, DriverError> {
    observe_through_door(case, home, window, backend, session_stub, door).await
}

/// [`mcp_session_observe`] through the compiled door, with the self-replay target started by
/// `stub` from the call answer it is to give, so a test can start a target whose accept or serve
/// fails.
pub(super) async fn observe_through_stub<F, Fut>(
    case: &Case,
    home: &Path,
    window: &Window,
    backend: Option<SocketAddr>,
    stub: F,
) -> Result<Observation, DriverError>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = RecordedTarget>,
{
    observe_through_door(case, home, window, backend, stub, &Door::compiled()).await
}

/// [`observe_through_stub`] through a listener built as `door` says.
async fn observe_through_door<F, Fut>(
    case: &Case,
    home: &Path,
    window: &Window,
    backend: Option<SocketAddr>,
    stub: F,
    door: &Door,
) -> Result<Observation, DriverError>
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = RecordedTarget>,
{
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| DriverError::Shape(format!("{} has no invocation", case.name)))?;
    // A pattern token is answered as its rule's sample, as every other transport answers it.
    let recording = super::with_pattern_samples(case, recorded_response(case)?);
    // Base64url-JSON placeholders expand before large bodies, as an HTTP case's do.
    let (invocation, recording) = b64_json::expanded_exchange(invocation, recording)
        .map_err(|error| DriverError::Shape(format!("{}: {}", case.name, error.0)))?;
    let (invocation, recording, lengths) = large_body::expanded_exchange(&invocation, recording);
    let mut leg = Leg(Vec::new()); // Stops the case's listener, then its stub, at `stop`.
    let (target, stub) = if let Some(backend) = backend {
        (backend, None)
    } else if case.backend == "up" {
        let stub = stub(expanded(recording, window)).await;
        (stub.addr, Some(stub))
    } else {
        (crate::common::refused_addr().await, None)
    };
    let addr = if case.target == "backend" {
        target
    } else {
        let backends = Backends::new([(case.family.as_str(), RouteBackend::Proxy)]);
        let (addr, listener) = session_listener(door, &backends, target, home).await;
        leg.0.push(listener);
        addr
    };
    let answered = session_call(addr, &invocation).await;
    leg.stop(stub).await.map_err(DriverError::Io)?; // A stub's accept or serve error fails the leg.
    let response = answered.map_err(DriverError::Differential)?;
    Ok(Observation {
        response: b64_json::contracted_response(
            large_body::contract(response, &lengths),
            &case.b64json_answers,
        ),
        db_delta: self_db_delta(case, window)?,
        side_effects: self_side_effects(case, window)?,
    })
}

/// The answer the session stub gives one message: a message without the replay key as its bearer
/// credential is refused with 401, `initialize` issues the session as an event stream, a later
/// message without that session is refused with 400, the notification gets 202, and the call gets
/// `call_reply` as an event stream.
pub(crate) fn stub_answer(
    message: &Value,
    authorization: Option<&str>,
    session: Option<&str>,
    call_reply: &Value,
) -> Response<Full<Bytes>> {
    let event_stream = |message: &Value| format!("event: message\ndata: {message}\n\n");
    let response = Response::builder();
    let method = message["method"].as_str();
    let answer = if authorization != Some(replay_bearer().as_str()) {
        response
            .status(401)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"missing credential")))
    } else if method == Some("initialize") {
        let result = json!({
            "jsonrpc": "2.0",
            "id": message["id"].clone(),
            "result": {
                "protocolVersion": message["params"]["protocolVersion"].clone(),
                "capabilities": {},
                "serverInfo": {"name": "replay-session-stub", "version": "1"},
            },
        });
        response
            .status(200)
            .header("content-type", "text/event-stream")
            .header(SESSION_HEADER, STUB_SESSION_ID)
            .body(Full::new(Bytes::from(event_stream(&result))))
    } else if session != Some(STUB_SESSION_ID) {
        response
            .status(400)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"missing session")))
    } else if method == Some("notifications/initialized") {
        response.status(202).body(Full::new(Bytes::new()))
    } else if method == Some("tools/call") {
        response
            .status(200)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(event_stream(call_reply))))
    } else {
        response
            .status(400)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"unexpected message")))
    };
    answer.expect("session stub answer")
}

/// The self-replay target of an MCP case over the http transport: a session stub whose call
/// answer is `call_reply`. Its accept error and each connection's serve error are kept for
/// [`RecordedTarget::stop`], so a stub fault fails the leg.
async fn session_stub(call_reply: Value) -> RecordedTarget {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the session stub");
    session_stub_on(listener, call_reply)
}

/// [`session_stub`] accepting its connections from `listener`, so a test can give it one whose
/// accept fails.
pub(super) fn session_stub_on(listener: impl Accept, call_reply: Value) -> RecordedTarget {
    spawn_listener_target(listener, move |stream| {
        let call_reply = call_reply.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let call_reply = call_reply.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = body
                    .collect()
                    .await
                    .map(|body| body.to_bytes())
                    .unwrap_or_default();
                let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let header = |name: &str| {
                    parts
                        .headers
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                };
                Ok::<_, Infallible>(stub_answer(
                    &message,
                    header("authorization"),
                    header(SESSION_HEADER),
                    &call_reply,
                ))
            }
        });
        serve_http1(stream, service)
    })
}
