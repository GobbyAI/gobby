//! The two spenders of the signed-request store (plan commit 28's reds; rulings 5c164d9d and
//! 7a077021): a signed protected-runs request is proved at the front door, which attaches the
//! existing agent caller and the proved operation only after the proof verifies and the nonce is
//! spent; a signed restart is proved by the native managed activation. Both spend the nonces the
//! runtime-signed family's route issues, from its one store. The owner is set through the test
//! seam (activation); production stays dormant until the cut.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use futures_util::future::BoxFuture;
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
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RUNTIME_SIGNED;
use gobby_runtime::signed::{MacFields, request_key, request_mac};
use hmac::{Hmac, Mac as _};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::Sha256;

use super::super::admission_runtime_public::{home, recording_backend, signing_key};
use super::{NONCE_PATH, activate};

const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";

/// What the spender family saw: the caller's class, the proved operation and the body it read.
type Served = Arc<Mutex<Vec<(String, Option<&'static str>, Bytes)>>>;

/// The signed admission boundary's body bound, R6's `MAX_MANAGED_BODY`.
const BODY_BOUND: usize = 1024 * 1024;

/// A native family serving the protected-runs GET, recording its admission. It stands in for
/// CRON's handler arm, which lands in the cut carrier.
struct Spender {
    served: Served,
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
        Router::new().route(
            PROTECTED_RUNS,
            get(move |request: Request<Body>| {
                let served = Arc::clone(&served);
                async move {
                    let (parts, body) = request.into_parts();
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
        parts.method == Method::GET && parts.uri.path() == PROTECTED_RUNS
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
    let spender: &'static Spender = Box::leak(Box::new(Spender {
        served: Arc::clone(&served),
    }));
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [&RUNTIME_SIGNED, spender];
    let routes = families
        .iter()
        .map(|family| (family.name().to_owned(), RouteBackend::Native))
        .collect::<BTreeMap<_, _>>();
    let table = RouteTable::new(&families, &routes, &state);
    (FrontDoor::new(state, table), served)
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
                method,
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

    /// The signed protected-runs request carrying `body`.
    fn protected_runs_carrying(&self, nonce: &str, mac: &str, body: Bytes) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(PROTECTED_RUNS)
            .header("host", "127.0.0.1:60887")
            .header("x-gobby-signed-payload", &self.payload)
            .header("x-gobby-signed-nonce", nonce)
            .header("x-gobby-signed-mac", mac)
            .body(Body::from(body))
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
