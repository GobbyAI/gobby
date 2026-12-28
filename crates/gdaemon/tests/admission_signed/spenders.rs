//! The two spenders of the signed-request store (plan commit 28's reds; rulings 5c164d9d and
//! 7a077021): a signed protected-runs request is proved at the front door, which attaches the
//! existing agent caller and the proved operation only after the proof verifies and the nonce is
//! spent; a signed restart is proved by the native managed activation. Both spend the nonces the
//! runtime-signed family's route issues, from its one store. The owner is set through the test
//! seam (activation); production stays dormant until the cut.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{StreamExt as _, stream};
use gobby_core::admission::{self, AgentClaims};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::admin_lifecycle::RESTART_PATH;
use gobby_daemon::admin_lifecycle::native_activation::{NativeManagedActivation, SignedProof};
use gobby_daemon::admin_lifecycle::ports::{
    ActivationCapabilityPort, CapabilityDecision, ManagedActivationPort, ManagedRequest,
    ManagedVerdict, PortUnavailable, SignedHeaders, VerifiedActivation,
};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::attach;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::front_door::pre_proof::PRE_PROOF_DEADLINE;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RUNTIME_SIGNED;
use gobby_runtime::signed::{MacFields, request_key, request_mac};
use hmac::{Hmac, Mac as _};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio::time::Instant;

use super::super::admission_runtime_public::{home, recording_backend, signing_key};
use super::{NONCE_PATH, activate};

#[path = "spenders/issuer.rs"]
mod issuer;

const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";

/// What the spender family saw: the caller's class, the proved operation and the body it read.
type Served = Arc<Mutex<Vec<(String, Option<&'static str>, Bytes)>>>;

/// The credential each request the spender family served carried in its extensions.
type Credentials = Arc<Mutex<Vec<Option<VerifiedCredential>>>>;

/// The signed admission boundary's body bound, R6's `MAX_MANAGED_BODY`.
const BODY_BOUND: usize = 1024 * 1024;

/// A native family serving the protected-runs GET, recording its admission. It stands in for
/// CRON's handler arm, which lands in the cut carrier. `claimed` is false for a spender that
/// does not claim the route, as CRON's does not without its protected service, so the request
/// is forwarded.
struct Spender {
    served: Served,
    credentials: Credentials,
    claimed: bool,
}

impl RouteFamily<FrontDoorState> for Spender {
    fn name(&self) -> &'static str {
        "signed_spender"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[PROTECTED_RUNS]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let served = Arc::clone(&self.served);
        let credentials = Arc::clone(&self.credentials);
        Router::new().route(
            PROTECTED_RUNS,
            get(move |request: Request<Body>| {
                let served = Arc::clone(&served);
                let credentials = Arc::clone(&credentials);
                async move {
                    let (parts, body) = request.into_parts();
                    let credential = parts.extensions.get::<VerifiedCredential>().cloned();
                    credentials.lock().unwrap().push(credential);
                    let class = match admission::of(&parts) {
                        admission::Admission::Admitted(caller) => format!("{:?}", caller.class()),
                        other => format!("{other:?}"),
                    };
                    let operation = admission::signed_operation(&parts);
                    let body = body.collect().await.expect("the body").to_bytes();
                    served.lock().unwrap().push((class, operation, body));
                    "spent"
                }
            }),
        )
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.claimed && parts.method == Method::GET && parts.uri.path() == PROTECTED_RUNS
    }
}

/// Every capability is live.
struct Live;

impl AgentAuthority for Live {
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

/// A door over the activated runtime-signed family and the spender, both Native.
async fn door(home: &tempfile::TempDir) -> (FrontDoor, Served) {
    let (target, _seen) = recording_backend().await;
    let routed = routed_door(home, target, RouteBackend::Native, true).await;
    (routed.door, routed.served)
}

/// A door over the activated runtime-signed family, Native, and the spender routed `backend`.
struct Routed {
    door: FrontDoor,
    state: FrontDoorState,
    served: Served,
    credentials: Credentials,
}

async fn routed_door(
    home: &tempfile::TempDir,
    target: SocketAddr,
    backend: RouteBackend,
    claimed: bool,
) -> Routed {
    activate(RouteBackend::Native).await;
    let auth = Arc::new(
        AuthState::new(
            "signed-spender-boot-secret".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let state = FrontDoorState::new(target, BackendState::Down, auth)
        .with_credential_home(home.path().to_path_buf())
        .with_agent_authority(Arc::new(Live));
    let served = Served::default();
    let credentials = Credentials::default();
    let spender: &'static Spender = Box::leak(Box::new(Spender {
        served: Arc::clone(&served),
        credentials: Arc::clone(&credentials),
        claimed,
    }));
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [&RUNTIME_SIGNED, spender];
    let routes = BTreeMap::from([
        (families[0].name().to_owned(), RouteBackend::Native),
        (spender.name().to_owned(), backend),
    ]);
    let table = RouteTable::new(&families, &routes, &state);
    Routed {
        door: FrontDoor::new(state.clone(), table),
        state,
        served,
        credentials,
    }
}

/// What the Python stand-in received: each forwarded path, with its body, or `None` when the
/// body stream failed before it completed.
type Upstream = Arc<Mutex<Vec<(String, Option<Bytes>)>>>;

/// Python's stand-in: it records each request it is sent and answers `"python"`.
async fn upstream() -> (SocketAddr, Upstream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("upstream");
    let addr = listener.local_addr().expect("upstream address");
    let seen = Upstream::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    async move {
                        let path = request.uri().path().to_owned();
                        let body = request.into_body().collect().await.ok();
                        record
                            .lock()
                            .unwrap()
                            .push((path, body.map(|body| body.to_bytes())));
                        let mut response =
                            Response::new(Full::new(Bytes::from_static(b"\"python\"")));
                        *response.status_mut() = StatusCode::OK;
                        Ok::<_, Infallible>(response)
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

/// A body that yields `prefix` and then fails, as a client that goes away mid-body.
fn failing_body(prefix: &'static [u8]) -> Body {
    Body::new(StreamBody::new(stream::iter([
        Ok(Frame::data(Bytes::from_static(prefix))),
        Err(std::io::Error::other("the client went away")),
    ])))
}

/// `request` declaring a body of `length` bytes.
fn declaring(mut request: Request<Body>, length: usize) -> Request<Body> {
    request
        .headers_mut()
        .insert("content-length", HeaderValue::from(length));
    request
}

fn python() -> (u16, Value) {
    (200, Value::String("python".into()))
}

async fn answer(door: &FrontDoor, request: Request<Body>) -> (u16, Value) {
    let peer = "127.0.0.1:4100".parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// A seat's capability under the vector key: its encoded payload and signature.
struct Capability {
    payload: String,
    signature: Vec<u8>,
}

impl Capability {
    fn new() -> Self {
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs(),
        )
        .expect("seconds");
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "agent_run_id": "52800000-0000-4000-8000-000000000012",
                "exp": now + 600,
                "iat": now - 10,
                "kind": "agent_run",
                "machine_id": "21000000-0000-4000-8000-000000000002",
                "project_id": "52800000-0000-4000-8000-000000000014",
                "session_id": "52800000-0000-4000-8000-000000000011",
            })
            .to_string(),
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&signing_key()).expect("key");
        mac.update(format!("gobby-agent-v1.{payload}").as_bytes());
        Self {
            payload,
            signature: mac.finalize().into_bytes().to_vec(),
        }
    }

    /// A nonce from the runtime-signed family's route at the door.
    async fn nonce(&self, door: &FrontDoor) -> String {
        let request = Request::builder()
            .method(Method::POST)
            .uri(NONCE_PATH)
            .header("host", "127.0.0.1:60887")
            .header("content-type", "application/json")
            .body(Body::from(json!({"payload": self.payload}).to_string()))
            .expect("a request");
        let (status, body) = answer(door, request).await;
        assert_eq!(status, 200, "the nonce route issues: {body}");
        body["nonce"].as_str().expect("a nonce").to_owned()
    }

    fn mac(&self, operation: &str, method: &Method, path: &str, nonce: &str) -> String {
        self.mac_over(operation, method, path, nonce, b"")
    }

    /// The MAC binding `body`.
    fn mac_over(
        &self,
        operation: &str,
        method: &Method,
        path: &str,
        nonce: &str,
        body: &[u8],
    ) -> String {
        request_mac(
            &request_key(&self.signature),
            &MacFields {
                operation,
                method: method.as_str(),
                path,
                query: "",
                body,
                nonce,
                payload: &self.payload,
            },
        )
        .expect("a MAC")
    }

    fn protected_runs(&self, nonce: &str, mac: &str) -> Request<Body> {
        self.protected_runs_carrying(nonce, mac, Bytes::new())
    }

    /// The signed protected-runs request carrying `body`, with the `content-length` a client
    /// sends with a body. The proxy forwards a GET body only when its length is declared.
    fn protected_runs_carrying(&self, nonce: &str, mac: &str, body: Bytes) -> Request<Body> {
        let length = body.len();
        let request = self.protected_runs_streaming(nonce, mac, Body::from(body));
        if length == 0 {
            request
        } else {
            declaring(request, length)
        }
    }

    /// The signed protected-runs request whose body yields a prefix and then fails, declaring
    /// a `content-length` longer than the prefix, as a client that goes away mid-body.
    fn protected_runs_failing(&self, nonce: &str, mac: &str) -> Request<Body> {
        let request = self.protected_runs_streaming(nonce, mac, failing_body(b"partial"));
        declaring(request, 64)
    }

    /// The signed protected-runs request whose body is `body`.
    fn protected_runs_streaming(&self, nonce: &str, mac: &str, body: Body) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(PROTECTED_RUNS)
            .header("host", "127.0.0.1:60887")
            .header("x-gobby-signed-payload", &self.payload)
            .header("x-gobby-signed-nonce", nonce)
            .header("x-gobby-signed-mac", mac)
            .body(body)
            .expect("a request")
    }
}

fn rejected() -> (u16, Value) {
    (
        401,
        json!({"error": "Request rejected", "code": "signed_request_rejected"}),
    )
}

#[tokio::test]
async fn signed_protected_runs_attaches_agent_and_operation_after_proof() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &mac)).await,
        (200, Value::String("spent".into()))
    );
    assert_eq!(
        *served.lock().unwrap(),
        vec![("Agent".to_owned(), Some("protected-runs"), Bytes::new())],
        "the family sees the agent caller and the proved operation"
    );
    // The front door spent the nonce: the same request is refused before the family.
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &mac)).await,
        rejected()
    );
    assert_eq!(served.lock().unwrap().len(), 1);
}

/// The signed proof reads no `Authorization` header, so it attaches no credential: a bearer the
/// request also carries was never verified and must not reach a family as a verified Bearer,
/// which an outbound forward would send on. A bearer-admitted agent keeps its verified Bearer
/// (`admission_grant::runtime_grant_caller_forwards_by_bearer`).
#[tokio::test]
async fn signed_protected_runs_attaches_no_unproven_bearer() {
    let home = home();
    let (target, _seen) = recording_backend().await;
    let routed = routed_door(&home, target, RouteBackend::Native, true).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let mut request = capability.protected_runs(&nonce, &mac);
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_static("Bearer unproven-signed-bearer"),
    );
    assert_eq!(
        answer(&routed.door, request).await,
        (200, Value::String("spent".into()))
    );
    assert_eq!(
        *routed.served.lock().unwrap(),
        vec![("Agent".to_owned(), Some("protected-runs"), Bytes::new())],
        "the signed proof admits the agent caller"
    );
    assert_eq!(
        *routed.credentials.lock().unwrap(),
        vec![None],
        "the signed proof attaches no credential from the unread Authorization header"
    );
}

#[tokio::test]
async fn signed_protected_runs_forged_refused_before_family() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    // A MAC for the restart operation proves nothing on protected-runs.
    let wrong = capability.mac("restart", &Method::POST, RESTART_PATH, &nonce);
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &wrong)).await,
        rejected()
    );
    assert_eq!(
        *served.lock().unwrap(),
        vec![],
        "the family is never reached"
    );
}

/// Python binds the received body into the MAC (middleware/auth.py:126-127,
/// auth_service.py:527); gobby#23059's finding on c542e233, ruling 161e79d9 (B).
#[tokio::test]
async fn signed_protected_runs_binds_the_body_it_carries() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let body = Bytes::from_static(b"{\"reason\":\"inspect\"}");
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &body,
    );
    assert_eq!(
        answer(
            &door,
            capability.protected_runs_carrying(&nonce, &mac, body.clone())
        )
        .await,
        (200, Value::String("spent".into()))
    );
    assert_eq!(
        *served.lock().unwrap(),
        vec![("Agent".to_owned(), Some("protected-runs"), body)],
        "the handler reads the body the proof bound"
    );
}

#[tokio::test]
async fn signed_protected_runs_refuses_a_body_its_mac_does_not_bind() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let carried = Bytes::from_static(b"{\"reason\":\"inspect\"}");
    assert_eq!(
        answer(
            &door,
            capability.protected_runs_carrying(&nonce, &mac, carried)
        )
        .await,
        rejected()
    );
    assert_eq!(
        *served.lock().unwrap(),
        vec![],
        "the family is never reached"
    );
    // The refusal spent nothing: the request its MAC binds is admitted on the same nonce.
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &mac)).await,
        (200, Value::String("spent".into()))
    );
}

/// A body at the bound is read and bound; one byte over is refused fail-closed, before the
/// family, with the nonce unspent.
#[tokio::test]
async fn signed_protected_runs_reads_a_body_up_to_the_bound() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let at_bound = Bytes::from(vec![b'a'; BODY_BOUND]);
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &at_bound,
    );
    assert_eq!(
        answer(
            &door,
            capability.protected_runs_carrying(&nonce, &mac, at_bound.clone())
        )
        .await,
        (200, Value::String("spent".into()))
    );
    assert_eq!(served.lock().unwrap().len(), 1);
    assert_eq!(served.lock().unwrap()[0].2.len(), BODY_BOUND);

    let over = Bytes::from(vec![b'a'; BODY_BOUND + 1]);
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &over,
    );
    assert_eq!(
        answer(
            &door,
            capability.protected_runs_carrying(&nonce, &mac, over)
        )
        .await,
        rejected()
    );
    assert_eq!(
        served.lock().unwrap().len(),
        1,
        "the family is never reached"
    );
    let empty = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &empty)).await,
        (200, Value::String("spent".into())),
        "the refused read spent nothing"
    );
}

/// gobby#23082's Medium on 7e06a6ef: the bounded read runs before the family decides whether it
/// claims the request. A route nothing claims is forwarded, so a body over the bound reaches
/// Python whole, as it would have without the read.
#[tokio::test]
async fn an_over_bound_signed_body_on_a_forwarded_route_reaches_python_whole() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let over = Bytes::from(vec![b'a'; BODY_BOUND + 1]);
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &over,
    );
    let request = capability.protected_runs_carrying(&nonce, &mac, over.clone());
    assert_eq!(answer(&routed.door, request).await, python());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(PROTECTED_RUNS.to_owned(), Some(over))],
        "Python receives the body that arrived"
    );
    assert_eq!(*routed.served.lock().unwrap(), vec![]);
}

/// Pins the recorded limitation (gobby#23088 ruling b77d35b1): the front door forwards a GET body
/// only when the request declares its length. A chunked GET's `transfer-encoding` is stripped as
/// hop-by-hop, and the forwarded body has no size hint, so hyper sends it as length 0: Python
/// receives an empty body and its answer is still served.
#[tokio::test]
async fn a_chunked_signed_get_body_reaches_python_empty_and_is_still_served() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let sent = Bytes::from_static(b"chunked");
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &sent,
    );
    let frames = [Ok::<_, std::io::Error>(Frame::data(sent))];
    let mut request = capability.protected_runs_streaming(
        &nonce,
        &mac,
        Body::new(StreamBody::new(stream::iter(frames))),
    );
    request
        .headers_mut()
        .insert("transfer-encoding", HeaderValue::from_static("chunked"));
    assert_eq!(answer(&routed.door, request).await, python());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(PROTECTED_RUNS.to_owned(), Some(Bytes::new()))],
        "Python receives an empty body"
    );
    assert_eq!(*routed.served.lock().unwrap(), vec![]);
}

/// A body that fails mid-read on a forwarded route is forwarded failing: Python never
/// receives a complete request whose body is empty or cut short.
#[tokio::test]
async fn a_failed_signed_body_read_on_a_forwarded_route_is_never_forwarded_complete() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let request = capability.protected_runs_failing(&nonce, &mac);
    let (status, _) = answer(&routed.door, request).await;
    assert_ne!(status, 200, "the failed body is not answered as a success");
    let completed: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, body)| body.is_some())
        .cloned()
        .collect();
    assert_eq!(completed, vec![], "no complete request reaches Python");
    assert_eq!(*routed.served.lock().unwrap(), vec![]);
}

/// A Compare route keeps Python's answer: the body over the bound reaches Python whole.
#[tokio::test]
async fn an_over_bound_signed_body_on_a_compare_route_reaches_python_whole() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Compare, true).await;
    let capability = Capability::new();
    let over = Bytes::from(vec![b'a'; BODY_BOUND + 1]);
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &over,
    );
    let request = capability.protected_runs_carrying(&nonce, &mac, over.clone());
    assert_eq!(answer(&routed.door, request).await, python());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(PROTECTED_RUNS.to_owned(), Some(over))],
        "Python receives the body that arrived"
    );
}

/// Compare forwards a body that fails mid-read with its error and skips the native leg.
#[tokio::test]
async fn a_failed_signed_body_read_on_a_compare_route_is_never_forwarded_complete() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Compare, true).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let request = capability.protected_runs_failing(&nonce, &mac);
    let (status, _) = answer(&routed.door, request).await;
    assert!(
        status >= 400,
        "expected an error response (400 from the upstream parser or 502 from a forwarding failure), got {status}"
    );
    assert!(
        seen.lock().unwrap().iter().all(|(_, body)| body.is_none()),
        "no complete request reaches Python"
    );
    assert_eq!(*routed.served.lock().unwrap(), vec![]);
}

/// The claimed Native spender refuses a body that fails mid-read, before the family and before
/// the proof, so its nonce is unspent.
#[tokio::test]
async fn a_failed_signed_body_read_on_the_native_spender_is_refused_with_the_nonce_unspent() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let request = capability.protected_runs_failing(&nonce, &mac);
    assert_eq!(answer(&door, request).await, rejected());
    assert_eq!(
        *served.lock().unwrap(),
        vec![],
        "the family is never reached"
    );
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &mac)).await,
        (200, Value::String("spent".into())),
        "the refused read spent nothing"
    );
}

/// A refused read leaves the request as it arrived: every frame read, the unread remainder and
/// its trailers, or the frames read and then the original error.
#[tokio::test]
async fn a_refused_signed_body_read_leaves_the_request_body_as_it_arrived() {
    let home = home();
    let (target, _seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let refused = Some(admission::Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("signed_request_rejected"),
    ));

    let mut trailers = HeaderMap::new();
    trailers.insert("x-trailer", HeaderValue::from_static("kept"));
    let frames = vec![
        Ok::<_, std::io::Error>(Frame::data(Bytes::from(vec![b'a'; BODY_BOUND]))),
        Ok(Frame::data(Bytes::from_static(b"bc"))),
        Ok(Frame::trailers(trailers.clone())),
    ];
    let mut request = capability.protected_runs_streaming(
        &nonce,
        &mac,
        Body::new(StreamBody::new(stream::iter(frames))),
    );
    assert_eq!(attach(&routed.state, &mut request).await, refused);
    let collected = request.into_body().collect().await.expect("the body");
    assert_eq!(
        collected.trailers(),
        Some(&trailers),
        "the trailers are kept"
    );
    let mut whole = vec![b'a'; BODY_BOUND];
    whole.extend_from_slice(b"bc");
    assert_eq!(
        collected.to_bytes(),
        Bytes::from(whole),
        "every byte is kept"
    );

    let mut request = capability.protected_runs_streaming(&nonce, &mac, failing_body(b"partial"));
    assert_eq!(attach(&routed.state, &mut request).await, refused);
    let mut body = request.into_body();
    let first = body
        .frame()
        .await
        .expect("a frame")
        .expect("the read prefix");
    assert_eq!(first.into_data().ok(), Some(Bytes::from_static(b"partial")));
    let error = body
        .frame()
        .await
        .expect("the error")
        .expect_err("the original error");
    assert!(
        error.to_string().contains("the client went away"),
        "{error}"
    );
}

/// gobby#23082's Medium on ea78b762: the read holds its data in one contiguous buffer, so many
/// small chunks retain no more than the bound. A refused read gives back that one buffer, then
/// the frame that crossed the bound, then the unread remainder.
#[tokio::test]
async fn a_signed_body_in_many_small_chunks_is_held_in_one_buffer() {
    const CHUNK: usize = 1024;
    let home = home();
    let (target, _seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let chunks = BODY_BOUND / CHUNK + 2;
    let frames =
        (0..chunks).map(|_| Ok::<_, std::io::Error>(Frame::data(Bytes::from(vec![b'a'; CHUNK]))));
    let mut request = capability.protected_runs_streaming(
        &nonce,
        &mac,
        Body::new(StreamBody::new(stream::iter(frames))),
    );
    assert!(attach(&routed.state, &mut request).await.is_some());
    let mut body = request.into_body();
    let mut sizes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.expect("a frame");
        sizes.push(frame.into_data().expect("data").len());
    }
    assert_eq!(
        sizes,
        vec![BODY_BOUND, CHUNK, CHUNK],
        "the buffered bound, the crossing frame, the unread remainder"
    );
}

/// Answers `request` at the door and returns the answer with the time it took. The outer bound
/// only turns a read with no deadline into a failure.
async fn answer_timed(door: &FrontDoor, request: Request<Body>) -> ((u16, Value), Duration) {
    let started = Instant::now();
    let answer = tokio::time::timeout(Duration::from_secs(60), answer(door, request))
        .await
        .expect("the signed body read ends at the pre-proof deadline");
    (answer, started.elapsed())
}

/// A signed body that stalls under the bound is refused at the pre-proof deadline, and no
/// earlier, before the family and before the proof, so its nonce is unspent.
async fn assert_stalled_signed_body_refused_at_the_deadline(body: Body) {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let request = capability.protected_runs_streaming(&nonce, &mac, body);
    let (refused, elapsed) = answer_timed(&door, request).await;
    assert_eq!(elapsed, PRE_PROOF_DEADLINE);
    assert_eq!(refused, rejected());
    assert_eq!(
        *served.lock().unwrap(),
        vec![],
        "the family is never reached"
    );
    assert_eq!(
        answer(&door, capability.protected_runs(&nonce, &mac)).await,
        (200, Value::String("spent".into())),
        "the refused read spent nothing"
    );
}

/// A signed body that sends one frame and then stalls is refused at the pre-proof deadline.
#[tokio::test(start_paused = true)]
async fn a_stalled_signed_body_is_refused_at_the_pre_proof_deadline() {
    let frames = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"signed")) })
        .chain(stream::pending());
    assert_stalled_signed_body_refused_at_the_deadline(Body::from_stream(frames)).await;
}

/// Zero-length frames keep no read open past the deadline: it is one total bound, not a
/// per-frame one.
#[tokio::test(start_paused = true)]
async fn a_signed_body_of_empty_frames_is_refused_at_the_pre_proof_deadline() {
    let frames = stream::unfold((), |()| async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Some((Ok::<_, Infallible>(Bytes::new()), ()))
    });
    assert_stalled_signed_body_refused_at_the_deadline(Body::from_stream(frames)).await;
}

/// A read the deadline cuts leaves the request as it arrived, as a refused read does: the
/// frames read before the deadline, then the unread remainder, so a request the family does
/// not claim is forwarded with every byte.
#[tokio::test(start_paused = true)]
async fn a_signed_body_read_cut_at_the_deadline_leaves_the_request_body_as_it_arrived() {
    let home = home();
    let (target, _seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let frames = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"read"))]).chain(
        stream::once(async {
            tokio::time::sleep(PRE_PROOF_DEADLINE + Duration::from_secs(1)).await;
            Ok(Bytes::from_static(b"-unread"))
        }),
    );
    let mut request = capability.protected_runs_streaming(&nonce, &mac, Body::from_stream(frames));
    let started = Instant::now();
    let refusal =
        tokio::time::timeout(Duration::from_secs(60), attach(&routed.state, &mut request))
            .await
            .expect("the signed body read ends at the pre-proof deadline");
    assert_eq!(started.elapsed(), PRE_PROOF_DEADLINE);
    assert_eq!(
        refusal,
        Some(admission::Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("signed_request_rejected"),
        ))
    );
    let collected = request.into_body().collect().await.expect("the body");
    assert_eq!(
        collected.to_bytes(),
        Bytes::from_static(b"read-unread"),
        "every byte is kept"
    );
}

/// gobby#23082 on d1741f553: the deadline is checked before each frame, so a frame that is
/// ready only at the deadline, and the frames ready after it, are never read, even when they
/// complete a body the MAC binds.
#[tokio::test(start_paused = true)]
async fn a_signed_body_frame_ready_at_the_deadline_is_refused() {
    let home = home();
    let (door, served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let body = Bytes::from_static(b"ab");
    let mac = capability.mac_over(
        "protected-runs",
        &Method::GET,
        PROTECTED_RUNS,
        &nonce,
        &body,
    );
    let frames = stream::once(async {
        tokio::time::sleep(PRE_PROOF_DEADLINE).await;
        Ok::<_, Infallible>(Bytes::from_static(b"a"))
    })
    .chain(stream::iter([Ok(Bytes::from_static(b"b"))]));
    let request = capability.protected_runs_streaming(&nonce, &mac, Body::from_stream(frames));
    let (refused, elapsed) = answer_timed(&door, declaring(request, body.len())).await;
    assert_eq!(elapsed, PRE_PROOF_DEADLINE);
    assert_eq!(refused, rejected());
    assert_eq!(
        *served.lock().unwrap(),
        vec![],
        "the family is never reached"
    );
    assert_eq!(
        answer(
            &door,
            capability.protected_runs_carrying(&nonce, &mac, body)
        )
        .await,
        (200, Value::String("spent".into())),
        "the refused read spent nothing"
    );
}

/// gobby#23082 on d1741f553: a read the deadline cuts on a route nothing claims is forwarded,
/// and Python receives every byte the client sent. Real time, since the forward crosses a
/// loopback socket.
#[tokio::test]
async fn a_signed_body_read_cut_at_the_deadline_on_a_forwarded_route_reaches_python_whole() {
    let home = home();
    let (target, seen) = upstream().await;
    let routed = routed_door(&home, target, RouteBackend::Native, false).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&routed.door).await;
    let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
    let frames = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"read"))]).chain(
        stream::once(async {
            tokio::time::sleep(PRE_PROOF_DEADLINE + Duration::from_millis(500)).await;
            Ok(Bytes::from_static(b"-unread"))
        }),
    );
    let request = capability.protected_runs_streaming(&nonce, &mac, Body::from_stream(frames));
    let (answered, elapsed) = answer_timed(&routed.door, declaring(request, 11)).await;
    assert!(elapsed >= PRE_PROOF_DEADLINE, "{elapsed:?}");
    assert_eq!(answered, python());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            PROTECTED_RUNS.to_owned(),
            Some(Bytes::from_static(b"read-unread"))
        )],
        "Python receives the body that arrived"
    );
    assert_eq!(*routed.served.lock().unwrap(), vec![]);
}

/// The worker binding, which a signed restart never reaches while the store is owned here.
#[derive(Default)]
struct Worker {
    calls: Mutex<usize>,
}

/// The worker binding as a port: a handle to the shared call count.
struct WorkerPort(Arc<Worker>);

impl ManagedActivationPort for WorkerPort {
    fn admit(
        &self,
        _request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        *self.0.calls.lock().unwrap() += 1;
        Box::pin(async { Ok(ManagedVerdict::Admitted) })
    }
}

struct Allow;

impl ActivationCapabilityPort for Allow {
    fn decide<'a>(
        &'a self,
        _activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>> {
        Box::pin(async { Ok(CapabilityDecision::Allowed) })
    }
}

#[tokio::test]
async fn issuer_and_spenders_share_one_store() {
    let home = home();
    let (door, _served) = door(&home).await;
    let capability = Capability::new();
    let nonce = capability.nonce(&door).await;
    let mac = capability.mac("restart", &Method::POST, RESTART_PATH, &nonce);
    let worker = Arc::new(Worker::default());
    let port = NativeManagedActivation::new(
        WorkerPort(Arc::clone(&worker)),
        Some(Arc::new(Allow)),
        SignedProof::runtime(home.path().to_owned(), Some(Arc::new(Live))),
    );
    let verdict = port
        .admit(ManagedRequest {
            method: Method::POST,
            raw_path: RESTART_PATH.to_owned(),
            raw_query: Bytes::new(),
            body: Bytes::new(),
            signed: Some(SignedHeaders {
                payload: capability.payload.clone(),
                nonce,
                mac,
            }),
            bearer: None,
            identity: HeaderMap::new(),
        })
        .await;
    assert!(
        matches!(verdict, Ok(ManagedVerdict::Admitted)),
        "the restart spends the route's nonce: {verdict:?}"
    );
    assert_eq!(
        *worker.calls.lock().unwrap(),
        0,
        "proved natively, not by the worker"
    );
}
