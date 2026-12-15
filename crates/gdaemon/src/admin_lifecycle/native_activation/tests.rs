//! The native signed activation (plan commit 28's reds; rulings 4fb7f84b and 105a24b3): the
//! signed proof first, the nonce spent once, then the capability through its narrow port, which
//! fails closed when unbound or unreachable. The interim binding asks the worker in bearer form,
//! with identity headers taken only from the verified claims.

use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use gobby_core::admission::AgentClaims;
use gobby_core::capability_signing_key::capability_signing_key_path;
use gobby_core::route_family::BoxFut;
use gobby_runtime::signed::{MacFields, SignedRequests, request_key, request_mac};
use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::watch;

use super::*;
use crate::admin_lifecycle::RESTART_PATH;
use crate::admin_lifecycle::bindings::WorkerManagedActivation;
use crate::admin_lifecycle::ports::SignedHeaders;
use crate::front_door::admission::agent::AuthorityUnavailable;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig, rig};

const KEY: [u8; 32] = [0x5a; 32];
const SESSION: &str = "52800000-0000-4000-8000-000000000001";
const RUN: &str = "52800000-0000-4000-8000-000000000002";
const MACHINE: &str = "52800000-0000-4000-8000-000000000003";
const PROJECT: &str = "52800000-0000-4000-8000-000000000004";
const OTHER_SESSION: &str = "52800000-0000-4000-8000-0000000000ff";
const REFUSED_DETAIL: &str = "managed_activation_refused: managed callers may not stop, start, \
     restart or cut over the daemon unless their definition holds activate_daemon; activation \
     follows the configured owner";

fn owned() -> bool {
    true
}

fn unowned() -> bool {
    false
}

fn now() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(elapsed.as_secs()).unwrap()
}

/// A Gobby home holding the capability signing key, owner-only.
fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    write_key(home.path());
    home
}

fn write_key(home: &Path) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(capability_signing_key_path(home))
        .unwrap();
    file.write_all(&KEY).unwrap();
}

fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

/// One seat's capability: its claims, encoded payload, signature and bearer form.
struct Capability {
    claims: AgentClaims,
    payload: String,
    signature: Vec<u8>,
}

impl Capability {
    fn new() -> Self {
        let (iat, exp) = (now() - 10, now() + 600);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "agent_run_id": RUN,
                "exp": exp,
                "iat": iat,
                "kind": "agent_run",
                "machine_id": MACHINE,
                "project_id": PROJECT,
                "session_id": SESSION,
            })
            .to_string(),
        );
        let signature = hmac(&KEY, format!("gobby-agent-v1.{payload}").as_bytes());
        Self {
            claims: AgentClaims {
                kind: "agent_run".into(),
                session_id: SESSION.into(),
                project_id: PROJECT.into(),
                machine_id: MACHINE.into(),
                agent_run_id: Some(RUN.into()),
                managed_execution_id: None,
                iat,
                exp,
            },
            payload,
            signature,
        }
    }

    fn bearer(&self) -> String {
        format!(
            "gobby-agent-v1.{}.{}",
            self.payload,
            URL_SAFE_NO_PAD.encode(&self.signature)
        )
    }

    /// A signed restart over a nonce `store` issued, with the caller's own identity headers.
    fn restart(&self, store: &SignedRequests, identity: HeaderMap) -> ManagedRequest {
        let nonce = store.issue(&self.payload).unwrap().expect("a nonce");
        let mac = request_mac(
            &request_key(&self.signature),
            &MacFields {
                operation: "restart",
                method: &Method::POST,
                path: RESTART_PATH,
                query: "",
                body: b"",
                nonce: &nonce,
                payload: &self.payload,
            },
        )
        .unwrap();
        ManagedRequest {
            method: Method::POST,
            raw_path: RESTART_PATH.to_owned(),
            raw_query: Bytes::new(),
            body: Bytes::new(),
            signed: Some(SignedHeaders {
                payload: self.payload.clone(),
                nonce,
                mac,
            }),
            bearer: None,
            identity,
        }
    }

    fn activation(&self) -> VerifiedActivation {
        VerifiedActivation {
            claims: self.claims.clone(),
            operation: "restart",
            bearer: Some(self.bearer()),
        }
    }
}

/// Another session's identity headers, as a caller could send them: every managed identity
/// header, each conflicting with the capability's claims.
fn foreign_identity() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (
            "x-gobby-caller-project-id",
            "52800000-0000-4000-8000-0000000000fe",
        ),
        ("x-gobby-project-id", "52800000-0000-4000-8000-0000000000fd"),
        ("x-gobby-session-id", OTHER_SESSION),
        (
            "x-gobby-agent-run-id",
            "52800000-0000-4000-8000-0000000000fc",
        ),
        (
            "x-gobby-managed-execution-id",
            "52800000-0000-4000-8000-0000000000fb",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
}

/// A store of its own, so no test sees another's nonces.
fn store() -> &'static SignedRequests {
    Box::leak(Box::new(SignedRequests::new(Instant::now)))
}

fn copy(request: &ManagedRequest) -> ManagedRequest {
    ManagedRequest {
        method: request.method.clone(),
        raw_path: request.raw_path.clone(),
        raw_query: request.raw_query.clone(),
        body: request.body.clone(),
        signed: request.signed.as_ref().map(|signed| SignedHeaders {
            payload: signed.payload.clone(),
            nonce: signed.nonce.clone(),
            mac: signed.mac.clone(),
        }),
        bearer: request.bearer.clone(),
        identity: request.identity.clone(),
    }
}

/// The worker binding, recording each request and admitting it.
#[derive(Default)]
struct Worker {
    seen: Mutex<Vec<ManagedRequest>>,
}

impl Worker {
    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl ManagedActivationPort for Arc<Worker> {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        self.seen.lock().unwrap().push(request);
        Box::pin(async { Ok(ManagedVerdict::Admitted) })
    }
}

/// A capability port answering one scripted decision and recording what it was asked.
struct Decide {
    answer: Result<CapabilityDecision, PortUnavailable>,
    seen: Mutex<Vec<VerifiedActivation>>,
}

impl Decide {
    fn answering(answer: Result<CapabilityDecision, PortUnavailable>) -> Arc<Self> {
        Arc::new(Self {
            answer,
            seen: Mutex::default(),
        })
    }

    fn seen(&self) -> Vec<VerifiedActivation> {
        self.seen.lock().unwrap().clone()
    }
}

impl ActivationCapabilityPort for Decide {
    fn decide<'a>(
        &'a self,
        activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>> {
        self.seen.lock().unwrap().push(activation.clone());
        let answer = self.answer.clone();
        Box::pin(async move { answer })
    }
}

/// Liveness fixed at one answer.
struct Live(bool);

impl AgentAuthority for Live {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        let live = self.0;
        Box::pin(async move { Ok(live) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

struct Rigged {
    home_dir: tempfile::TempDir,
    store: &'static SignedRequests,
    worker: Arc<Worker>,
    port: NativeManagedActivation<Arc<Worker>>,
}

fn rigged(
    owner: fn() -> bool,
    capability: Option<Arc<dyn ActivationCapabilityPort>>,
    authority: Option<Arc<dyn AgentAuthority>>,
) -> Rigged {
    let home = home();
    let store = store();
    let worker = Arc::new(Worker::default());
    let port = NativeManagedActivation::new(
        Arc::clone(&worker),
        capability,
        SignedProof {
            store,
            owner,
            home: home.path().to_owned(),
            authority,
        },
    );
    Rigged {
        home_dir: home,
        store,
        worker,
        port,
    }
}

fn live() -> Option<Arc<dyn AgentAuthority>> {
    Some(Arc::new(Live(true)))
}

fn rejected(code: &str) -> Result<ManagedVerdict, PortUnavailable> {
    Ok(ManagedVerdict::Refused {
        status: StatusCode::UNAUTHORIZED,
        body: json!({"error": "Request rejected", "code": code}),
    })
}

fn incapable() -> CapabilityDecision {
    CapabilityDecision::Refused {
        status: StatusCode::FORBIDDEN,
        body: json!({ "detail": REFUSED_DETAIL }),
    }
}

/// The verdict, comparable: `ManagedVerdict` carries no `PartialEq`.
fn shown(
    verdict: Result<ManagedVerdict, PortUnavailable>,
) -> Result<(u16, Value), PortUnavailable> {
    verdict.map(|verdict| match verdict {
        ManagedVerdict::Admitted => (200, Value::Null),
        ManagedVerdict::Refused { status, body } => (status.as_u16(), body),
    })
}

/// The native signed-restart refusal goes on the wire `error` then `code`, as Python's does.
/// `Value` equality ignores key order, so only the response bytes pin it.
#[tokio::test]
async fn signed_refusal_body_is_error_then_code_on_the_wire() {
    let ManagedVerdict::Refused { status, body } = super::rejected("signed_request_rejected")
    else {
        panic!("a signed refusal refuses");
    };
    let response = crate::admin_lifecycle::bodies::response(status, body);
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("the body")
        .to_bytes();
    assert_eq!(
        &bytes[..],
        br#"{"error":"Request rejected","code":"signed_request_rejected"}"#
    );
}

#[tokio::test]
async fn signed_owner_unset_delegates_to_the_worker_unchanged() {
    let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
    let rig = rigged(unowned, Some(decide.clone()), live());
    let request = Capability::new().restart(rig.store, foreign_identity());
    let sent = copy(&request);
    let verdict = rig.port.admit(request).await;
    assert_eq!(shown(verdict), Ok((200, Value::Null)));
    assert_eq!(*rig.worker.seen.lock().unwrap(), vec![sent]);
    assert_eq!(decide.seen(), vec![]);
}

#[tokio::test]
async fn signed_forged_mac_refused_before_capability_and_worker() {
    let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
    let rig = rigged(owned, Some(decide.clone()), live());
    let capability = Capability::new();
    let genuine = capability.restart(rig.store, HeaderMap::new());
    let mut forged = copy(&genuine);
    if let Some(signed) = forged.signed.as_mut() {
        signed.mac = "0".repeat(64);
    }
    assert_eq!(
        shown(rig.port.admit(forged).await),
        shown(rejected("signed_request_rejected"))
    );
    assert_eq!(
        decide.seen(),
        vec![],
        "no capability decision before the proof"
    );
    assert_eq!(
        rig.worker.calls(),
        0,
        "the worker never decides a signed restart"
    );
    // The forged MAC left the nonce spendable: the seat's own request still admits.
    assert_eq!(shown(rig.port.admit(genuine).await), Ok((200, Value::Null)));
    assert_eq!(decide.seen(), vec![capability.activation()]);
}

#[tokio::test]
async fn signed_capable_admitted_after_proof() {
    let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
    let rig = rigged(owned, Some(decide.clone()), live());
    let capability = Capability::new();
    let request = capability.restart(rig.store, HeaderMap::new());
    assert_eq!(shown(rig.port.admit(request).await), Ok((200, Value::Null)));
    assert_eq!(decide.seen(), vec![capability.activation()]);
    assert_eq!(rig.worker.calls(), 0);
}

#[tokio::test]
async fn signed_incapable_refused_after_nonce_spent_once() {
    let decide = Decide::answering(Ok(incapable()));
    let rig = rigged(owned, Some(decide.clone()), live());
    let capability = Capability::new();
    let request = capability.restart(rig.store, HeaderMap::new());
    let replay = copy(&request);
    assert_eq!(
        shown(rig.port.admit(request).await),
        Ok((403, json!({ "detail": REFUSED_DETAIL })))
    );
    assert_eq!(decide.seen(), vec![capability.activation()]);
    // The proof came first and spent the nonce: the same request is refused as a replay, with
    // no second capability decision.
    assert_eq!(
        shown(rig.port.admit(replay).await),
        shown(rejected("signed_request_rejected"))
    );
    assert_eq!(decide.seen().len(), 1);
    assert_eq!(rig.worker.calls(), 0);
}

#[tokio::test]
async fn signed_unbound_capability_port_refuses() {
    let rig = rigged(owned, None, live());
    let request = Capability::new().restart(rig.store, HeaderMap::new());
    let replay = copy(&request);
    assert_eq!(shown(rig.port.admit(request).await), Err(PortUnavailable));
    assert_eq!(
        rig.worker.calls(),
        0,
        "an unbound port never falls back to the worker"
    );
    assert_eq!(
        shown(rig.port.admit(replay).await),
        shown(rejected("signed_request_rejected")),
        "the proof ran first and spent the nonce"
    );
}

#[tokio::test]
async fn signed_capability_port_unreachable_fails_closed() {
    let decide = Decide::answering(Err(PortUnavailable));
    let rig = rigged(owned, Some(decide.clone()), live());
    let capability = Capability::new();
    let request = capability.restart(rig.store, HeaderMap::new());
    assert_eq!(shown(rig.port.admit(request).await), Err(PortUnavailable));
    assert_eq!(decide.seen(), vec![capability.activation()]);
    assert_eq!(rig.worker.calls(), 0);
}

#[tokio::test]
async fn signed_run_inactive_refused_before_capability() {
    let not_live: Option<Arc<dyn AgentAuthority>> = Some(Arc::new(Live(false)));
    for (case, authority) in [("not live", not_live), ("no authority", None)] {
        let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
        let rig = rigged(owned, Some(decide.clone()), authority);
        let request = Capability::new().restart(rig.store, HeaderMap::new());
        assert_eq!(
            shown(rig.port.admit(request).await),
            shown(rejected("run_inactive")),
            "{case}"
        );
        assert_eq!(decide.seen(), vec![], "{case}");
        assert_eq!(rig.worker.calls(), 0, "{case}");
    }
}

#[tokio::test]
async fn nonce_issued_before_replacement_is_refused_after() {
    let capability = Capability::new();
    let predecessor = rigged(
        owned,
        Some(Decide::answering(Ok(CapabilityDecision::Allowed))),
        live(),
    );
    // The successor is a new process: the same home and key, a store of its own.
    let successor = NativeManagedActivation::new(
        Arc::clone(&predecessor.worker),
        Some(
            Decide::answering(Ok(CapabilityDecision::Allowed)) as Arc<dyn ActivationCapabilityPort>
        ),
        SignedProof {
            store: store(),
            owner: owned,
            home: predecessor.home_dir.path().to_owned(),
            authority: live(),
        },
    );
    let issued_before = capability.restart(predecessor.store, HeaderMap::new());
    let kept = copy(&issued_before);
    assert_eq!(
        shown(successor.admit(issued_before).await),
        shown(rejected("signed_request_rejected")),
        "the successor's store never issued that nonce"
    );
    let fresh = capability.restart(successor.proof.store, HeaderMap::new());
    assert_eq!(
        shown(successor.admit(fresh).await),
        Ok((200, Value::Null)),
        "a nonce the successor issued admits"
    );
    // The refused nonce was a live one of the predecessor's store, unspent by the refusal.
    assert_eq!(
        shown(predecessor.port.admit(kept).await),
        Ok((200, Value::Null))
    );
    assert_eq!(
        predecessor.worker.calls(),
        0,
        "every admission above was native"
    );
}

fn ops(rig: &Rig) -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(Some(rig.ops.clone())).1)
}

/// The header pairs the op was sent.
fn sent_headers(params: &Value) -> Value {
    let text = params["headers"].as_str().unwrap_or("null");
    serde_json::from_str(text).expect("the op's headers are JSON text")
}

#[tokio::test]
async fn branch_b_identity_headers_from_claims_only() {
    let worker_rig = rig([Answer::Reply(json!({"admitted": true}))]);
    let capability_port: Arc<dyn ActivationCapabilityPort> = Arc::new(
        WorkerActivationCapability::new(WorkerManagedActivation::new(ops(&worker_rig))),
    );
    let rig = rigged(owned, Some(capability_port), live());
    let capability = Capability::new();
    // The caller sends another session's identity headers beside its own signed proof.
    let request = capability.restart(rig.store, foreign_identity());
    assert_eq!(shown(rig.port.admit(request).await), Ok((200, Value::Null)));
    assert_eq!(
        rig.worker.calls(),
        0,
        "the signed form never reaches the worker"
    );
    let frames = worker_rig.worker.frames();
    let [(op, params)] = frames.as_slice() else {
        panic!("one capability decision: {frames:?}")
    };
    assert_eq!(op, "admit_managed_activation");
    assert_eq!(params["method"], "POST");
    assert_eq!(params["raw_path"], RESTART_PATH);
    assert_eq!(
        sent_headers(params),
        json!([
            ["authorization", format!("Bearer {}", capability.bearer())],
            ["x-gobby-caller-project-id", PROJECT],
            ["x-gobby-project-id", PROJECT],
            ["x-gobby-session-id", SESSION],
            ["x-gobby-agent-run-id", RUN],
        ]),
        "only the verified capability and identity synthesized from its claims"
    );
}

#[tokio::test]
async fn branch_b_passes_the_workers_answer_as_the_decision() {
    let refusal = json!({ "detail": REFUSED_DETAIL });
    let worker_rig = rig([
        Answer::Reply(json!({"admitted": true})),
        Answer::Reply(json!({"admitted": false, "status": 403, "body": refusal})),
    ]);
    let port = WorkerActivationCapability::new(WorkerManagedActivation::new(ops(&worker_rig)));
    let activation = Capability::new().activation();
    assert_eq!(
        port.decide(&activation).await,
        Ok(CapabilityDecision::Allowed)
    );
    assert_eq!(port.decide(&activation).await, Ok(incapable()));
}

#[tokio::test]
async fn branch_b_refuses_without_the_verified_bearer() {
    let worker_rig = rig([Answer::Reply(json!({"admitted": true}))]);
    let port = WorkerActivationCapability::new(WorkerManagedActivation::new(ops(&worker_rig)));
    let activation = VerifiedActivation {
        bearer: None,
        ..Capability::new().activation()
    };
    assert_eq!(port.decide(&activation).await, Err(PortUnavailable));
    assert_eq!(
        worker_rig.worker.frames(),
        vec![],
        "no decision is asked without the verified capability"
    );
}

#[test]
fn verified_activation_debug_redacts_the_bearer() {
    let capability = Capability::new();
    let shown = format!("{:?}", capability.activation());
    assert!(!shown.contains(&capability.bearer()), "{shown}");
    assert!(!shown.contains(&capability.payload), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
}

/// The worker request the interim binding sends carries the reconstructed bearer, so its
/// Debug form shows only that one is present (gobby#23082's Low on c542e233).
#[test]
fn managed_request_debug_redacts_the_bearer() {
    let capability = Capability::new();
    let request = ManagedRequest {
        method: Method::POST,
        raw_path: RESTART_PATH.to_owned(),
        raw_query: Bytes::new(),
        body: Bytes::new(),
        signed: None,
        bearer: Some(capability.bearer()),
        identity: HeaderMap::new(),
    };
    let shown = format!("{request:?}");
    assert!(!shown.contains(&capability.bearer()), "{shown}");
    assert!(shown.contains("bearer: true"), "{shown}");
}
