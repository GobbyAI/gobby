//! The hooks family under Native meets the worker gate a forward meets: every request the
//! forward refuses gets the forward's own 503, before the family's admission, the body or the
//! family, and a request it admits reaches the family. Front-door authentication answers first
//! under both backends.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use axum::routing::any;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_ingress::node_hooks::{RECEIPTS_PATH, REPLAY_PATH};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, Instant, timeout};

use super::{Worker, open};
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState, auth};
use crate::lifecycle::stop::control::{StopControl, StopIntent, StopRequest};
use crate::lifecycle::worker_ops::StopFlag;

const EXECUTE: &str = "/api/hooks/execute";
const MARKER: &str = "x-gobby-hook-replay";
const PEER: &str = "127.0.0.1:4100";

/// One request: its method, path and headers.
type Case<'a> = (Method, &'a str, &'a [(&'a str, &'a str)]);

/// Every request the stand-in family's router or claim rows served.
static SERVED: AtomicUsize = AtomicUsize::new(0);
static COUNTER_SCOPE: Mutex<()> = Mutex::const_new(());

/// Resolves the one synthetic operator key.
struct Keys(String);

impl auth::KeyResolver for Keys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> auth::ResolveFuture<'a> {
        let known = key_hash == self.0;
        Box::pin(async move {
            Ok(known.then(|| auth::KeyIdentity {
                user_id: "synthetic-user".into(),
                machine_id: "synthetic-machine".into(),
                key_id: "synthetic-key".into(),
            }))
        })
    }
}

/// A worker whose front door resolves the bearer `known` names.
async fn keyed_worker(known: &str) -> Worker {
    let mut worker = Worker::listen().await;
    let keys = Arc::new(Keys(api_key_format::hash(known)));
    worker.state.auth = Arc::new(
        auth::AuthState::new(
            "test-secret".into(),
            Some(keys as Arc<dyn auth::KeyResolver>),
            Default::default(),
        )
        .expect("auth"),
    );
    worker
}

const fn node_claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static CLAIMS: [RouteClaim; 2] = [node_claim(REPLAY_PATH), node_claim(RECEIPTS_PATH)];

/// The hooks family's shape, its prefix and its node claim rows, counting what it serves.
struct Hooks;

impl RouteFamily<FrontDoorState> for Hooks {
    fn name(&self) -> &'static str {
        HOOKS_FAMILY
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/hooks"]
    }
    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route(
            "/api/hooks/{*rest}",
            any(|| async {
                SERVED.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }),
        )
    }
    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }
    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async {
            SERVED.fetch_add(1, Ordering::SeqCst);
            Err(Response::new(Body::empty()))
        })
    }
}

static HOOKS: Hooks = Hooks;

fn door(worker: &Worker, backend: RouteBackend) -> FrontDoor {
    let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), backend)]);
    let table = RouteTable::new(&[&HOOKS], &routes, &worker.state);
    FrontDoor::new(worker.state.clone(), table)
}

fn request(method: Method, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from("{}")).expect("request")
}

async fn answer(door: &FrontDoor, request: Request<Body>) -> (StatusCode, Value) {
    let response = door
        .handle(request, PEER.parse().expect("peer"), false)
        .await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn served() -> usize {
    SERVED.load(Ordering::SeqCst)
}

/// Each request answers Native exactly as Proxy does: the forward's 503 with the admission
/// in `state`, and nothing served, written or forwarded.
async fn refused_alike(worker: &Worker, state: &str, cases: &[Case<'_>]) {
    let native = door(worker, RouteBackend::Native);
    let proxy = door(worker, RouteBackend::Proxy);
    assert!(!cases.is_empty(), "the refusal cases are not empty");
    for (method, path, headers) in cases {
        let before = (served(), worker.writes.load(Ordering::SeqCst));
        let native_answer = answer(&native, request(method.clone(), path, headers)).await;
        let proxy_answer = answer(&proxy, request(method.clone(), path, headers)).await;
        assert_eq!(
            native_answer, proxy_answer,
            "{state} {method} {path} {headers:?}: Native answers as Proxy does"
        );
        let (status, body) = native_answer;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{state} {method} {path}: {body}"
        );
        assert_eq!(
            body["backend"]["admission"]["state"], state,
            "{state} {method} {path}: the 503 reports the admission: {body}"
        );
        assert_eq!(
            (served(), worker.writes.load(Ordering::SeqCst)),
            before,
            "{state} {method} {path}: a refused request is served and written nowhere"
        );
    }
    worker.assert_no_connections();
}

#[tokio::test]
async fn native_hooks_meet_the_worker_gate_a_forward_meets() {
    let _counter = COUNTER_SCOPE.lock().await;
    let known = format!("Bearer {}", api_key_format::encode(&[7; 32]));
    let unknown = format!("Bearer {}", api_key_format::encode(&[9; 32]));
    let worker = keyed_worker(&known["Bearer ".len()..]).await;
    let native = door(&worker, RouteBackend::Native);
    let keyed: &[(&str, &str)] = &[("authorization", &known)];
    let marked: &[(&str, &str)] = &[("authorization", &known), (MARKER, "1")];
    let upgrade: &[(&str, &str)] = &[("upgrade", "websocket"), ("connection", "Upgrade")];

    // Unbound refuses everything, reads included.
    refused_alike(
        &worker,
        "unbound",
        &[
            (Method::POST, EXECUTE, &[]),
            (Method::POST, EXECUTE, &[(MARKER, "1")]),
            (Method::GET, "/api/hooks/status", &[]),
            (Method::POST, REPLAY_PATH, &[]),
            (Method::POST, RECEIPTS_PATH, &[]),
        ],
    )
    .await;

    // Pending refuses every write but a marked execute, and every upgrade, before the body
    // (the malformed `{}` envelope) is read.
    worker.writer.bound(1);
    refused_alike(
        &worker,
        "pending",
        &[
            (Method::POST, EXECUTE, &[]),
            (Method::POST, EXECUTE, &[(MARKER, "true")]),
            (Method::POST, EXECUTE, &[(MARKER, "1"), (MARKER, "1")]),
            (Method::POST, REPLAY_PATH, &[]),
            (Method::POST, RECEIPTS_PATH, &[]),
            (Method::GET, "/api/hooks/status", upgrade),
        ],
    )
    .await;

    // A keyed read, and a keyed marked execute, pass the gate alike: Proxy forwards each to
    // the worker and Native serves each in the family, with the same status.
    let proxy = door(&worker, RouteBackend::Proxy);
    let admitted: [Case<'_>; 2] = [
        (Method::GET, "/api/hooks/status", keyed),
        (Method::POST, EXECUTE, marked),
    ];
    for (method, path, headers) in admitted {
        let before = (served(), worker.connections.load(Ordering::SeqCst));
        let (native_status, native_body) =
            answer(&native, request(method.clone(), path, headers)).await;
        assert_eq!(
            (served(), worker.connections.load(Ordering::SeqCst)),
            (before.0 + 1, before.1),
            "pending {method} {path}: Native serves it in the family, not the worker: \
             {native_status} {native_body}"
        );
        let (proxy_status, proxy_body) =
            answer(&proxy, request(method.clone(), path, headers)).await;
        assert!(
            proxy_body["status"] == "ok" && served() == before.0 + 1,
            "pending {method} {path}: Proxy forwards it to the worker: {proxy_body}"
        );
        assert_eq!(
            (native_status, proxy_status),
            (StatusCode::OK, StatusCode::OK),
            "pending {method} {path}: both backends admit it"
        );
    }

    // The marker only lifts the gate: a marked execute with an unknown key gets the front
    // door's authentication refusal under both backends, and nothing serves it.
    let wrong: &[(&str, &str)] = &[("authorization", &unknown), (MARKER, "1")];
    let before = (served(), worker.connections.load(Ordering::SeqCst));
    let native_answer = answer(&native, request(Method::POST, EXECUTE, wrong)).await;
    let proxy_answer = answer(&proxy, request(Method::POST, EXECUTE, wrong)).await;
    assert_eq!(
        native_answer, proxy_answer,
        "an unknown key: Native answers as Proxy does"
    );
    assert_eq!(
        (native_answer.0, &native_answer.1["code"]),
        (StatusCode::UNAUTHORIZED, &Value::from("missing_auth")),
        "an unknown key is refused by authentication: {}",
        native_answer.1
    );
    assert_eq!(
        (served(), worker.connections.load(Ordering::SeqCst)),
        before,
        "a refused marked execute is served and forwarded nowhere"
    );

    // Open admits the unmarked execute.
    worker.seal(true);
    assert!(worker.writer.slot_ok(1, RecoverySlot::PipelineRecovery));
    assert!(worker.writer.worker_serving(1));
    let before = (served(), worker.writes.load(Ordering::SeqCst));
    let (status, _) = answer(&native, request(Method::POST, EXECUTE, keyed)).await;
    assert_eq!(status, StatusCode::OK, "an open generation admits the hook");
    assert_eq!(
        (served(), worker.writes.load(Ordering::SeqCst)),
        (before.0 + 1, before.1),
        "the open hook was served in the family, not the worker"
    );
}

fn stop_request(intent: StopIntent) -> StopRequest {
    StopRequest {
        intent,
        drain_terminals: false,
        source: "test",
        marker: None,
    }
}

fn shutdown_reply() -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "Daemon is shutting down", "code": "shutdown_in_progress"}),
    )
}

async fn bytes(door: &FrontDoor, request: Request<Body>) -> (StatusCode, axum::body::Bytes) {
    let response = door
        .handle(request, PEER.parse().expect("peer"), false)
        .await;
    let status = response.status();
    (
        status,
        to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body"),
    )
}

#[tokio::test]
async fn only_a_dispatched_stop_selects_live_execute_and_keeps_auth_and_replay() {
    let _counter = COUNTER_SCOPE.lock().await;
    let key = api_key_format::encode(&[7; 32]);
    let known = format!("Bearer {key}");
    let invalid = format!("Bearer {}", api_key_format::encode(&[9; 32]));
    let keyed: &[(&str, &str)] = &[("authorization", &known)];
    let marked: &[(&str, &str)] = &[("authorization", &known), (MARKER, "1")];
    let mut worker = keyed_worker(&key).await;
    open(&worker.writer, 1);
    let ordinary = door(&worker, RouteBackend::Native);
    let (control, mut requests) = StopControl::new();
    control.attach_worker(StopFlag::new(), 1);
    worker.state.worker_stop = Some(control.worker_stop_view());
    let stopping = door(&worker, RouteBackend::Native);

    let reserve = control.begin(Instant::now()).expect("reserve");
    let native_count = served();
    assert_eq!(
        answer(&stopping, request(Method::POST, EXECUTE, keyed))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(served(), native_count + 1);
    drop(reserve);

    let stale = control
        .begin_admitted(Instant::now(), control.admitted_under())
        .expect("reserve admitted stop");
    assert!(stale.hand_off(stop_request(StopIntent::Stop)).is_ok());
    requests.end_lifetime();
    assert!(requests.try_recv().is_none());
    assert_eq!(
        answer(&stopping, request(Method::POST, EXECUTE, keyed))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(served(), native_count + 2);
    worker.assert_no_connections();

    let reserve = control.begin(Instant::now()).expect("reserve again");
    assert!(reserve.hand_off(stop_request(StopIntent::Stop)).is_ok());
    assert!(requests.try_recv().is_some());
    for headers in [&[][..], &[("authorization", invalid.as_str())][..]] {
        let before = bytes(&ordinary, request(Method::POST, EXECUTE, headers)).await;
        assert_eq!(before.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            bytes(&stopping, request(Method::POST, EXECUTE, headers)).await,
            before
        );
    }
    worker.assert_no_connections();
    assert_eq!(
        answer(&stopping, request(Method::POST, EXECUTE, marked))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(served(), native_count + 3);
    worker.assert_no_connections();

    let forwarded = answer(&stopping, request(Method::POST, EXECUTE, keyed)).await;
    assert_eq!(forwarded, (StatusCode::OK, json!({"status": "ok"})));
    assert_eq!(served(), native_count + 3);
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);

    worker.writer.worker_exited(1);
    worker.writer.reset(1);
    assert_eq!(
        answer(&stopping, request(Method::POST, EXECUTE, keyed)).await,
        shutdown_reply()
    );
    for (method, path, headers) in [
        (Method::POST, EXECUTE, marked),
        (Method::POST, REPLAY_PATH, keyed),
        (Method::POST, RECEIPTS_PATH, keyed),
        (Method::POST, "/api/other", keyed),
    ] {
        let before = bytes(&ordinary, request(method.clone(), path, headers)).await;
        assert_eq!(before.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            bytes(&stopping, request(method, path, headers)).await,
            before
        );
    }
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);
    assert_eq!(served(), native_count + 3);
}

#[tokio::test]
async fn stopping_hook_response_cannot_outlive_exit_or_replacement() {
    let _counter = COUNTER_SCOPE.lock().await;
    for intent in [StopIntent::Stop, StopIntent::Restart] {
        let key = api_key_format::encode(&[7; 32]);
        let known = format!("Bearer {key}");
        let keyed: &[(&str, &str)] = &[("authorization", &known)];
        let mut worker = keyed_worker(&key).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind worker");
        worker.state.target = listener.local_addr().expect("worker address");
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            EXECUTE,
            any({
                let (entered, release, hits) = (entered.clone(), release.clone(), hits.clone());
                move || {
                    let (entered, release, hits) = (entered.clone(), release.clone(), hits.clone());
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        StatusCode::OK
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        open(&worker.writer, 1);
        let (control, mut requests) = StopControl::new();
        control.attach_worker(StopFlag::new(), 1);
        worker.state.worker_stop = Some(control.worker_stop_view());
        let reserve = control.begin(Instant::now()).expect("reserve stop");
        assert!(reserve.hand_off(stop_request(intent)).is_ok());
        assert!(requests.try_recv().is_some());
        let native_count = served();
        let stopping = door(&worker, RouteBackend::Native);
        let old_request = request(Method::POST, EXECUTE, keyed);
        let old = tokio::spawn(async move { answer(&stopping, old_request).await });
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("old worker dispatches once");
        worker.writer.worker_exited(1);
        worker.writer.reset(1);
        let fresh = door(&worker, RouteBackend::Native);
        if intent == StopIntent::Restart {
            let gap = answer(&fresh, request(Method::POST, EXECUTE, keyed)).await;
            assert_eq!(gap.0, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(gap.1["status"], "unavailable");
            requests.finish_generation();
            control.attach_worker(StopFlag::new(), 2);
            open(&worker.writer, 2);
            assert_eq!(
                answer(&fresh, request(Method::POST, EXECUTE, keyed))
                    .await
                    .0,
                StatusCode::OK
            );
            assert_eq!(served(), native_count + 1);
        } else {
            assert_eq!(
                answer(&fresh, request(Method::POST, EXECUTE, keyed)).await,
                shutdown_reply()
            );
            assert_eq!(served(), native_count);
        }
        release.notify_one();
        assert_eq!(
            timeout(Duration::from_secs(5), old)
                .await
                .expect("old answer")
                .expect("request task"),
            shutdown_reply()
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "only the old request dispatched"
        );
        server.abort();
    }
}
