use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{FrontDoorState, auth, health, proxy, ws};
use crate::front_door::worker_admission::{AdmissionState, AdmissionWriter};
use gobby_core::recovery_step::RecoverySlot;

#[path = "auth_order.rs"]
mod auth_order;
#[path = "fence.rs"]
mod fence;
#[path = "native_hooks.rs"]
mod native_hooks;

struct Worker {
    state: FrontDoorState,
    writer: AdmissionWriter,
    connections: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    listener: JoinHandle<()>,
}

impl Worker {
    async fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let listener_task = tokio::spawn({
            let connections = connections.clone();
            let writes = writes.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let writes = writes.clone();
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |request: Request<hyper::body::Incoming>| {
                                    if request.method() == Method::POST {
                                        writes.fetch_add(1, Ordering::SeqCst);
                                    }
                                    async {
                                        Ok::<_, std::convert::Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .header("content-type", "application/json")
                                                .body(Body::from(r#"{"status":"ok"}"#))
                                                .unwrap(),
                                        )
                                    }
                                }),
                            )
                            .await;
                    });
                }
            }
        });
        let auth =
            Arc::new(auth::AuthState::new("test-secret".into(), None, Default::default()).unwrap());
        let mut state = FrontDoorState::new(target, health::BackendState::Starting, auth);
        let (writer, admission) = AdmissionWriter::new();
        state.admission = Some(admission);
        writer.reset(1);
        Self {
            state,
            writer,
            connections,
            writes,
            listener: listener_task,
        }
    }

    fn seal(&self, complete: bool) {
        let cause = (!complete).then_some(RecoverySlot::HookBarrierClassification);
        self.writer.carry_set(1, complete, cause);
    }

    fn assert_no_connections(&self) {
        assert_eq!(self.connections.load(Ordering::SeqCst), 0);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

fn request(method: Method, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

fn upgrade(request: &mut Request<Body>) {
    request
        .headers_mut()
        .insert("upgrade", "websocket".parse().unwrap());
    request
        .headers_mut()
        .insert("connection", "Upgrade".parse().unwrap());
}

async fn unavailable(response: Response<Body>) -> Value {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "unavailable");
    assert!(body["backend"]["admission"].is_object());
    body
}

#[cfg(unix)]
#[tokio::test]
async fn admission_503_keeps_the_supervisor_state_for_every_worker_leg() {
    use crate::state::RuntimeState;
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::BackendStatus;
    use std::time::Duration;
    use tokio::sync::watch;

    let worker = Worker::listen().await;
    let mut state = worker.state.clone();
    let (backend, statuses) = watch::channel(BackendStatus::Backoff {
        delay: Duration::from_secs(1),
    });
    let (_wait, backend_wait) = watch::channel(None);
    state.runtime = Some(Arc::new(RuntimeState {
        mode: RunMode::Standalone,
        lease: None,
        lease_state: None,
        backend: statuses,
        backend_wait,
        write_token: Default::default(),
        terminal_route: Default::default(),
    }));
    let proxy_routes = super::routes::RouteTable::new(&[], &Default::default(), &state);
    let proxy_door = super::FrontDoor::new(state.clone(), proxy_routes);

    state.ws_listener = true;
    state.native_ws = state.native_ws.with_admission(state.admission.clone());
    let native_routes = super::routes::RouteTable::new(&[], &Default::default(), &state);
    assert_eq!(
        native_routes.claim_owner(&Method::GET, "/example", true),
        Some("ws_native")
    );
    let native_door = super::FrontDoor::new(state, native_routes);
    let peer = worker.state.target;
    for (status, expected) in [
        (
            BackendStatus::Backoff {
                delay: Duration::from_secs(1),
            },
            "down",
        ),
        (BackendStatus::Stopped, "down"),
        (BackendStatus::Starting { pid: 42 }, "starting"),
    ] {
        backend.send_replace(status);
        let mut proxy_upgrade = request(Method::GET, "/example");
        upgrade(&mut proxy_upgrade);
        let mut native_upgrade = request(Method::GET, "/example");
        upgrade(&mut native_upgrade);
        let mut observed = Vec::new();
        for (door, req) in [
            (&proxy_door, request(Method::GET, "/example")),
            (&proxy_door, proxy_upgrade),
            (&native_door, native_upgrade),
        ] {
            let body = unavailable(door.handle(req, peer, false).await).await;
            assert_eq!(body["backend"]["admission"]["state"], "unbound");
            observed.push(body["backend"]["state"].as_str().unwrap().to_owned());
        }
        assert_eq!(observed, [expected; 3], "HTTP, spliced WS, native WS");
    }
    worker.assert_no_connections();
}

#[tokio::test]
async fn every_worker_leg_refuses_unbound_admission_without_connecting() {
    use crate::websocket::{publish, subscriptions::EntryMode, transport::NativeWs};
    use gobby_terminals::write_api::TokenSlot;

    let worker = Worker::listen().await;
    let state = &worker.state;
    let token = TokenSlot::default();
    let _credential = token.install("test-backend-token".into());
    let websocket = NativeWs::new(
        Default::default(),
        "test-secret".into(),
        Some(token),
        state.target,
    )
    .with_admission(state.admission.clone());
    let bind = Request::post("/_gobby/ws/bind")
        .header("x-gobby-front-door", "test-secret")
        .header("x-gobby-backend-token", "test-backend-token")
        .body(Body::from(
            r#"{"max_message_size":8192,"ping_interval":1,"ping_timeout":1}"#,
        ))
        .unwrap();
    assert_eq!(
        publish::handle(&websocket, bind, state.target)
            .await
            .status(),
        StatusCode::OK
    );

    assert!(matches!(
        proxy::try_forward(state, request(Method::GET, "/example")).await,
        Err(proxy::ForwardError::Unavailable)
    ));
    let mut websocket_request = request(Method::GET, "/example");
    upgrade(&mut websocket_request);
    websocket_request
        .headers_mut()
        .insert("sec-websocket-version", "13".parse().unwrap());
    websocket_request.headers_mut().insert(
        "sec-websocket-key",
        "dGhlIHNhbXBsZSBub25jZQ==".parse().unwrap(),
    );
    let (parts, _) = websocket_request.into_parts();
    unavailable(ws::splice(state, Request::from_parts(parts.clone(), Body::empty())).await).await;
    unavailable(
        websocket
            .accept(
                Request::from_parts(parts.clone(), Body::empty()),
                EntryMode::Direct,
                state.target,
            )
            .await,
    )
    .await;
    worker.assert_no_connections();

    worker.writer.bound(1);
    let mut replay_upgrade = Request::from_parts(parts, Body::empty());
    *replay_upgrade.method_mut() = Method::POST;
    *replay_upgrade.uri_mut() = "/api/hooks/execute".parse().unwrap();
    replay_upgrade
        .headers_mut()
        .insert("x-gobby-hook-replay", "1".parse().unwrap());
    unavailable(
        websocket
            .accept(replay_upgrade, EntryMode::Direct, state.target)
            .await,
    )
    .await;
    worker.assert_no_connections();
}

#[tokio::test]
async fn worker_admission_refuses_writes_and_upgrades_before_any_backend_connection() {
    for complete in [None, Some(true), Some(false)] {
        let worker = Worker::listen().await;
        worker.writer.bound(1);
        if let Some(complete) = complete {
            worker.seal(complete);
        }
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            unavailable(proxy::forward(&worker.state, request(method, "/example")).await).await;
        }
        for mut req in [
            request(Method::GET, "/example"),
            request(Method::POST, "/api/hooks/execute"),
        ] {
            req.headers_mut()
                .insert("x-gobby-hook-replay", "1".parse().unwrap());
            upgrade(&mut req);
            let (parts, _) = req.into_parts();
            unavailable(
                proxy::forward(
                    &worker.state,
                    Request::from_parts(parts.clone(), Body::empty()),
                )
                .await,
            )
            .await;
            for ws_listener in [false, true] {
                let mut state = worker.state.clone();
                state.ws_listener = ws_listener;
                unavailable(
                    ws::splice(&state, Request::from_parts(parts.clone(), Body::empty())).await,
                )
                .await;
            }
        }
        worker.assert_no_connections();
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let response = proxy::try_forward(&worker.state, request(method, "/example"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }
}

#[tokio::test]
async fn worker_admission_requires_one_exact_marker_and_raw_path_in_pending() {
    let worker = Worker::listen().await;
    const PATH: &str = "/api/hooks/execute";
    unavailable(proxy::forward(&worker.state, request(Method::GET, "/example")).await).await;
    let mut req = request(Method::GET, "/example");
    upgrade(&mut req);
    unavailable(ws::splice(&worker.state, req).await).await;
    worker.writer.bound(1);

    for (path, markers) in [
        ("/api/hooks/%65xecute", &["1"][..]),
        ("/api/hooks/execute%0A", &["1"]),
        ("/api/Hooks/execute", &["1"]),
        ("/api/hooks/execute/", &["1"]),
        ("//api/hooks/execute", &["1"]),
        (PATH, &["true"]),
        (PATH, &[" 1"]),
        (PATH, &["1", "1"]),
        (PATH, &[]),
    ] {
        let mut req = request(Method::POST, path);
        for marker in markers {
            req.headers_mut()
                .append("x-gobby-hook-replay", marker.parse().unwrap());
        }
        unavailable(proxy::forward(&worker.state, req).await).await;
    }
    worker.assert_no_connections();
    assert_eq!(worker.writes.load(Ordering::SeqCst), 0);

    for path in [PATH, "/api/hooks/execute?x=1"] {
        let mut req = request(Method::POST, path);
        req.headers_mut()
            .insert("x-gobby-hook-replay", "1".parse().unwrap());
        assert_eq!(
            proxy::forward(&worker.state, req).await.status(),
            StatusCode::OK
        );
    }
    assert_eq!(worker.writes.load(Ordering::SeqCst), 2);

    worker.seal(true);
    let mut req = request(Method::POST, PATH);
    req.headers_mut()
        .insert("x-gobby-hook-replay", "1".parse().unwrap());
    unavailable(proxy::forward(&worker.state, req).await).await;
    assert!(worker.writer.slot_ok(1, RecoverySlot::DeadHandoffResume));
    assert!(worker.writer.worker_serving(1));
    assert_eq!(
        proxy::forward(&worker.state, request(Method::POST, PATH))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(worker.writes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn admission_snapshot_reset_cancels_wait_and_ignores_late_events() {
    let (writer, handle) = AdmissionWriter::new();
    writer.reset(1);
    assert_eq!(handle.snapshot().generation, 1);
    assert_eq!(handle.snapshot().state, AdmissionState::Unbound);
    assert!(!handle.is_open());
    writer.bound(1);
    assert_eq!(handle.snapshot().state, AdmissionState::Pending);
    writer.carry_set(1, false, Some(RecoverySlot::HookBarrierClassification));
    assert_eq!(
        handle.snapshot().state,
        AdmissionState::Sealed { complete: false }
    );
    assert!(!writer.slot_ok(1, RecoverySlot::DeadHandoffResume));
    assert!(!writer.worker_serving(1));
    let wait = handle.wait_open(1);
    tokio::pin!(wait);
    assert_eq!(futures_util::poll!(&mut wait), Poll::Pending);
    writer.reset(1);
    assert!(wait.await.is_err());
    writer.reset(2);
    assert!(!writer.slot_ok(1, RecoverySlot::WakeReplayOpen));
    assert_eq!(handle.snapshot().state, AdmissionState::Unbound);
    writer.bound(2);
    writer.carry_set(2, true, None);
    assert_eq!(
        handle.snapshot().state,
        AdmissionState::Sealed { complete: true }
    );
    assert!(!handle.is_open());
    assert!(writer.slot_ok(2, RecoverySlot::WakeReplayOpen));
    assert_eq!(handle.snapshot().state, AdmissionState::ReadyToServe);
    assert_eq!(handle.snapshot().report()["state"], "sealed");
    assert!(!handle.is_open());
    assert!(!writer.worker_serving(1));
    assert!(writer.worker_serving(2));
    assert_eq!(handle.snapshot().state, AdmissionState::Open);
    assert!(handle.is_open());
    assert!(handle.wait_open(2).await.is_ok());
}

#[tokio::test]
async fn protected_run_probe_is_refused_unbound_and_reaches_a_sealed_worker() {
    const PROBE: &str = "/api/admin/cron/protected-runs";
    let worker = Worker::listen().await;
    let body = unavailable(proxy::forward(&worker.state, request(Method::GET, PROBE)).await).await;
    assert_eq!(body["backend"]["admission"]["state"], "unbound");
    assert_eq!(body["backend"]["admission"]["opened_worker_live"], true);
    worker.assert_no_connections();

    worker.writer.bound(1);
    worker.seal(false);
    let response = proxy::forward(&worker.state, request(Method::GET, PROBE)).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a sealed gate admits the GET"
    );
    assert_eq!(worker.connections.load(Ordering::SeqCst), 1);
}

fn open(writer: &AdmissionWriter, generation: u64) {
    writer.reset(generation);
    writer.bound(generation);
    writer.carry_set(generation, true, None);
    assert!(writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
    assert!(writer.worker_serving(generation));
}

#[test]
fn opened_worker_live_starts_true_at_supervisor_start() {
    let (_writer, handle) = AdmissionWriter::new();
    let snapshot = handle.snapshot();
    assert_eq!(snapshot.state, AdmissionState::Unbound);
    assert!(
        snapshot.opened_worker_live,
        "a fresh supervisor cannot prove no worker is live"
    );
    assert_eq!(snapshot.report()["opened_worker_live"], true);
}

#[test]
fn opened_worker_live_clears_only_at_the_opened_workers_observed_exit() {
    let (writer, handle) = AdmissionWriter::new();
    open(&writer, 1);
    assert!(handle.snapshot().opened_worker_live);
    // The drain resets admission before the opened worker exits; the flag survives that.
    writer.reset(1);
    assert!(handle.snapshot().opened_worker_live);
    writer.worker_exited(1);
    let snapshot = handle.snapshot();
    assert!(!snapshot.opened_worker_live);
    assert_eq!(snapshot.report()["opened_worker_live"], false);
    // The next generation starts with no opened worker live, and stays so until it opens.
    writer.reset(2);
    assert!(!handle.snapshot().opened_worker_live);
    open(&writer, 2);
    assert!(handle.snapshot().opened_worker_live, "Open sets the flag");
    writer.reset(3);
    assert!(
        handle.snapshot().opened_worker_live,
        "a reset keeps the flag"
    );
}

#[test]
fn opened_worker_live_is_never_cleared_by_a_generation_that_did_not_open() {
    let (writer, handle) = AdmissionWriter::new();
    // A fresh supervisor's generations that never open leave the conservative flag alone.
    writer.reset(1);
    writer.bound(1);
    writer.carry_set(1, false, Some(RecoverySlot::HookBarrierClassification));
    writer.worker_exited(1);
    assert!(handle.snapshot().opened_worker_live);
    writer.reset(2);
    writer.bound(2);
    writer.carry_set(2, true, None);
    writer.worker_exited(2);
    assert!(handle.snapshot().opened_worker_live);
    // An opened generation's flag is not cleared by another generation's exit.
    open(&writer, 3);
    writer.worker_exited(2);
    writer.worker_exited(4);
    assert!(handle.snapshot().opened_worker_live);
    writer.worker_exited(3);
    assert!(!handle.snapshot().opened_worker_live);
}

#[test]
fn incomplete_admission_logs_once_per_generation_with_the_slot_and_count() {
    use std::io::{self, Write};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let output = Output::default();
    let logger = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    tracing::subscriber::with_default(logger, || {
        let (writer, _) = AdmissionWriter::new();
        for generation in [1, 2] {
            writer.reset(generation);
            writer.bound(generation);
            for _ in 0..2 {
                writer.carry_set(
                    generation,
                    false,
                    Some(RecoverySlot::HookBarrierClassification),
                );
            }
        }
    });
    let bytes = output.0.lock().unwrap();
    let lines = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    for (index, line) in lines.into_iter().enumerate() {
        assert!(line.contains("ERROR"));
        assert!(line.contains("hook_barrier_classification"));
        assert!(line.contains(&format!("incomplete_generations={}", index + 1)));
    }
}

#[tokio::test]
async fn worker_admission_blocks_dispatch_posts_until_the_worker_serves() {
    let worker = Worker::listen().await;
    let table = super::routes::RouteTable::new(&[], &Default::default(), &worker.state);
    let door = super::FrontDoor::new(worker.state.clone(), table);
    let paths = [
        "/mcp",
        "/api/mcp/synthetic/tools/send_message",
        "/api/pipelines/run",
    ];
    worker.writer.bound(1);
    for path in paths {
        unavailable(
            door.handle(request(Method::POST, path), worker.state.target, false)
                .await,
        )
        .await;
    }
    worker.seal(true);
    for path in paths {
        unavailable(
            door.handle(request(Method::POST, path), worker.state.target, false)
                .await,
        )
        .await;
    }
    assert!(worker.writer.slot_ok(1, RecoverySlot::DeadHandoffResume));
    unavailable(
        door.handle(request(Method::POST, paths[0]), worker.state.target, false)
            .await,
    )
    .await;
    worker.assert_no_connections();
    assert_eq!(worker.writes.load(Ordering::SeqCst), 0);
    assert!(worker.writer.worker_serving(1));
    assert_eq!(
        door.handle(request(Method::POST, paths[0]), worker.state.target, false)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn compare_health_preserves_worker_parity_and_includes_the_admission_report() {
    use gobby_core::bootstrap::RouteBackend;

    let mut worker = Worker::listen().await;
    let home = tempfile::tempdir().unwrap();
    worker.state.compare_log = Some(Arc::new(
        super::compare::CompareLog::open(home.path()).unwrap(),
    ));
    worker.writer.bound(1);
    worker.seal(false);
    let table = super::routes::RouteTable::new(
        &[&health::HealthFamily],
        &[("health".into(), RouteBackend::Compare)].into(),
        &worker.state,
    );
    let door = super::FrontDoor::new(worker.state.clone(), table);
    let response = door
        .handle(
            request(Method::GET, "/api/health"),
            worker.state.target,
            false,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["gdaemon"]["admission"]["state"], "sealed");

    let log =
        std::fs::read_to_string(home.path().join("logs").join(super::compare::LOG_FILE)).unwrap();
    let line: super::compare::Record = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(line.outcome, super::compare::Outcome::Match);
    assert_eq!(line.detail, None);
}

#[cfg(unix)]
mod recovery_publication {
    use super::*;
    use crate::front_door::worker_admission::AdmissionHandle;
    use crate::lifecycle::recovery::driver::{RecoveryDriver, RecoveryRow};
    use crate::lifecycle::recovery::{SlotOwner, SlotSpec};
    use crate::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::FamilyContext;
    use gobby_core::recovery_step::{Reached, RecoveryProgress, RecoveryRegistry};
    use gobby_core::startup_step::StepOutcome;
    use serde_json::json;

    const OPEN: &str = "services.communications_inbound_open";
    const ORDER: &[SlotSpec] = &[
        slot(RecoverySlot::HookInboxDrain, "fixture.drain"),
        slot(RecoverySlot::HookBarrierClassification, "fixture.classify"),
        slot(RecoverySlot::DeadHandoffResume, "fixture.handoff"),
        slot(RecoverySlot::WakeReplayOpen, "fixture.wake"),
        slot(
            RecoverySlot::CompletionSubscriberRecovery,
            "fixture.completion",
        ),
        slot(RecoverySlot::PipelineRecovery, "fixture.pipeline"),
        slot(RecoverySlot::RecoveryReady, "fixture.ready"),
    ];

    const fn slot(slot: RecoverySlot, op: &'static str) -> SlotSpec {
        SlotSpec {
            slot,
            python_op: Some(op),
            owner: SlotOwner::R3,
            census: &[],
            hub_only: false,
            node_only: false,
        }
    }

    struct Row;

    impl RecoveryRow for Row {
        fn pending(&self) {}
        fn ready(&self) {}
        fn record(&self, _: &'static str, _: StepOutcome) {}
    }

    #[derive(Default, Clone, Copy)]
    struct Script {
        fail_drain: bool,
        fail_classify: bool,
        fail_first_hold: bool,
        fail_all_holds: bool,
        fail_inbound: bool,
    }

    struct Channel {
        script: Script,
        progress: RecoveryProgress,
        admission: AdmissionHandle,
        seen: Vec<(String, AdmissionState, Reached, Value)>,
    }

    impl WorkerChannel for Channel {
        async fn exchange(&mut self, request: &[u8], _: usize) -> Result<Vec<u8>, ChannelError> {
            let frame: Value = serde_json::from_slice(request).unwrap();
            let op = frame["body"]["op"].as_str().unwrap();
            self.seen.push((
                op.into(),
                self.admission.snapshot().state,
                self.progress.current(),
                frame["body"]["params"].clone(),
            ));
            let script = self.script;
            let result = match op {
                "fixture.drain" if script.fail_drain => None,
                "fixture.drain" => Some(json!({
                    "_type": "HookInboxBarrierResult", "replayed": 0, "timed_out": false,
                    "unresolved_run_ids": [], "unresolved_session_ids": [], "residue_hook_count": 0,
                    "live_hook_count": 0, "receipt_count": 0,
                })),
                "fixture.classify" => Some(json!({
                    "settled": !script.fail_classify, "session_recovery_safe": !script.fail_classify,
                    "excluded_session_ids": [], "queued_run_ids": [], "queued_session_ids": [],
                })),
                "fixture.handoff" if script.fail_first_hold => None,
                "fixture.handoff" | "fixture.wake" | "fixture.completion" | "fixture.pipeline"
                    if script.fail_all_holds =>
                {
                    None
                }
                "fixture.pipeline" => Some(json!({"completed": [], "errors": []})),
                "fixture.ready" => Some(json!(true)),
                OPEN if script.fail_inbound => None,
                _ => Some(json!(0)),
            };
            let mut reply = json!({"protocol_version": 1, "generation": frame["generation"], "operation_id": frame["operation_id"]});
            if let Some(value) = result {
                reply["result"] = value;
            } else {
                reply["error"] = json!({"code": "op_failed", "message": "fixture"});
            }
            Ok(serde_json::to_vec(&reply).unwrap())
        }
    }

    async fn run(script: Script, mode: RunMode, attach: bool) -> (Channel, bool) {
        let progress = RecoveryProgress::new();
        let (writer, admission) = AdmissionWriter::new();
        let driver = RecoveryDriver::new(
            ORDER,
            RecoveryRegistry::default().freeze(),
            Vec::new(),
            FamilyContext::unconfigured(),
            progress.clone(),
            mode,
            10,
        );
        let driver = if attach {
            driver.with_admission(writer.clone())
        } else {
            driver
        };
        let mut channel = Channel {
            script,
            progress,
            admission,
            seen: Vec::new(),
        };
        let round = driver.begin_round(&Row);
        writer.bound(round.n);
        let mut session = WorkerSession::new(1).unwrap();
        let result = driver
            .run_order(&mut channel, &mut session, round, 20, &Row)
            .await;
        (channel, result.is_ok())
    }

    #[tokio::test]
    async fn publishes_the_sealed_carry_and_opens_inbound_after_the_first_successful_hold() {
        let script = Script {
            fail_first_hold: true,
            fail_inbound: true,
            ..Script::default()
        };
        let (channel, succeeded) = run(script, RunMode::Standalone, true).await;
        let (control, control_succeeded) = run(script, RunMode::Standalone, false).await;
        assert!(succeeded && control_succeeded);
        let ops: Vec<_> = channel.seen.iter().map(|entry| entry.0.as_str()).collect();
        assert_eq!(
            ops,
            [
                "fixture.drain",
                "fixture.classify",
                "fixture.handoff",
                "fixture.wake",
                OPEN,
                "fixture.completion",
                "fixture.pipeline",
                "fixture.ready"
            ]
        );
        assert_eq!(channel.seen[1].1, AdmissionState::Pending);
        assert_eq!(channel.seen[2].1, AdmissionState::Sealed { complete: true });
        assert_eq!(channel.seen[3].1, AdmissionState::Sealed { complete: true });
        assert_eq!(channel.seen[4].1, AdmissionState::ReadyToServe);
        assert!(
            channel.seen[4]
                .2
                .succeeded
                .contains(&RecoverySlot::WakeReplayOpen)
        );
        assert_eq!(
            channel.seen.last().unwrap().3,
            control.seen.last().unwrap().3
        );
        assert_eq!(channel.progress.current(), control.progress.current());
        let prerequisite = [RecoverySlot::WakeReplayOpen];
        assert_eq!(
            channel.progress.wait_satisfied(&prerequisite).await,
            control.progress.wait_satisfied(&prerequisite).await
        );
    }

    #[tokio::test]
    async fn skips_inbound_for_incomplete_all_failed_and_node_attempts() {
        for (script, mode, expected, cause, succeeds) in [
            (
                Script {
                    fail_drain: true,
                    ..Script::default()
                },
                RunMode::Standalone,
                AdmissionState::Sealed { complete: false },
                Some(RecoverySlot::HookInboxDrain),
                false,
            ),
            (
                Script {
                    fail_classify: true,
                    ..Script::default()
                },
                RunMode::Standalone,
                AdmissionState::Sealed { complete: false },
                Some(RecoverySlot::HookBarrierClassification),
                false,
            ),
            (
                Script {
                    fail_all_holds: true,
                    ..Script::default()
                },
                RunMode::Standalone,
                AdmissionState::Sealed { complete: true },
                None,
                true,
            ),
            (
                Script::default(),
                RunMode::Node,
                AdmissionState::ReadyToServe,
                None,
                true,
            ),
        ] {
            let (channel, succeeded) = run(script, mode, true).await;
            assert_eq!(succeeded, succeeds);
            let snapshot = channel.admission.snapshot();
            assert_eq!(snapshot.state, expected);
            assert_eq!(snapshot.failing_slot, cause);
            assert_eq!(snapshot.incomplete_generations, u64::from(cause.is_some()));
            assert!(channel.seen.iter().all(|entry| entry.0 != OPEN));
            if cause.is_some() {
                assert!(channel.seen.iter().all(|entry| !matches!(
                    entry.0.as_str(),
                    "fixture.wake" | "fixture.completion"
                )));
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn periodic_admission_waits_for_open_and_sealed_or_superseded_generations_start_no_group() {
    use crate::lifecycle::worker_handshake::RunnerMode;
    use crate::periodic::{
        self, AdmissionDeps, Attachment, Cadence, Delivered, GroupOrigin, GroupSpec,
        PeriodicRequest, PortError, PortFuture, Registry, SegmentSpec, WorkerPort,
    };
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::{Instant, timeout};

    struct Port(mpsc::UnboundedSender<PeriodicRequest>);

    impl WorkerPort for Port {
        fn request(&self, request: PeriodicRequest) -> PortFuture {
            let schedule = matches!(request, PeriodicRequest::Schedule { .. });
            self.0.send(request).unwrap();
            Box::pin(async move {
                if !schedule {
                    return Err(PortError::Closed);
                }
                let now = Instant::now();
                Ok(Delivered {
                    reply: json!({"groups": [{"group": "fixture", "first_run_ms": 0, "segments": [{"kind": "python", "segment": 0}]}]}),
                    dispatched_at: now,
                    received_at: now,
                })
            })
        }
    }

    let (writer, handle) = AdmissionWriter::new();
    let registry = Registry::new(vec![GroupSpec {
        group: "fixture".into(),
        origin: GroupOrigin::WorkerRow,
        segments: vec![SegmentSpec::Python {
            steps: vec!["fixture".into()],
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: Duration::from_secs(1),
        },
    }]);
    let driver = periodic::start(
        RunnerMode::Rust,
        Arc::new(registry),
        AdmissionDeps { hub: true },
    )
    .unwrap();
    let (tx, mut requests) = mpsc::unbounded_channel();
    // Generation 1 seals with an incomplete barrier and never opens; generation 2 seals
    // complete but is superseded before a slot opens it; generation 3 opens.
    for generation in [1, 2, 3] {
        writer.reset(generation);
        writer.bound(generation);
        if generation == 1 {
            writer.carry_set(
                generation,
                false,
                Some(RecoverySlot::HookBarrierClassification),
            );
        } else {
            writer.carry_set(generation, true, None);
        }
        driver.attach_after_open(
            Attachment {
                generation,
                port: Arc::new(Port(tx.clone())),
                succeeded: Default::default(),
                held: Default::default(),
                owner_proof: None,
            },
            handle.clone(),
            generation,
        );
        assert!(
            timeout(Duration::from_millis(10), requests.recv())
                .await
                .is_err()
        );
        if generation == 1 {
            assert!(!writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
            assert!(
                timeout(Duration::from_secs(60), requests.recv())
                    .await
                    .is_err(),
                "a sealed generation sends no periodic.schedule or periodic.start"
            );
            driver.detach(generation);
            assert!(
                timeout(Duration::from_millis(10), requests.recv())
                    .await
                    .is_err()
            );
        } else if generation == 2 {
            writer.reset(generation);
            assert!(handle.wait_open(generation).await.is_err());
            driver.detach(generation);
            assert!(
                timeout(Duration::from_millis(10), requests.recv())
                    .await
                    .is_err()
            );
        } else {
            assert!(writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
            assert!(writer.worker_serving(generation));
            assert!(matches!(
                requests.recv().await,
                Some(PeriodicRequest::Schedule { generation: 3, .. })
            ));
            assert!(matches!(
                requests.recv().await,
                Some(PeriodicRequest::Start { .. })
            ));
        }
    }
    driver.lease_lost().await;
}

#[cfg(unix)]
#[tokio::test]
async fn admission_leaves_native_claims_and_node_hub_relay_available() {
    let worker = Worker::listen().await;
    let table = super::routes::RouteTable::new(&[], &Default::default(), &worker.state);
    let door = super::FrontDoor::new(worker.state.clone(), table);
    for pending in [false, true] {
        if pending {
            worker.writer.bound(1);
        }
        let response = door
            .handle(
                request(Method::POST, "/api/internal/nodes/synthetic"),
                worker.state.target,
                false,
            )
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    worker.assert_no_connections();

    let bootstrap = gobby_core::bootstrap::parse_hub_database_bootstrap(&format!(
        "datastore_mode: remote\nhub_daemon_url: http://{}\napi_key: synthetic-key\n",
        worker.state.target
    ))
    .unwrap()
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("bootstrap.yaml");
    let (node, _claim) = crate::state::NodeServices::prepare(&bootstrap, &path, home.path())
        .unwrap()
        .unwrap();
    let door = super::FrontDoor::node(node, false);
    let response = door
        .handle(
            request(Method::POST, "/example"),
            worker.state.target,
            false,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_websocket_admission_refuses_direct_and_closes_browser_upgrade() {
    use crate::websocket::subscriptions::EntryMode;

    let worker = Worker::listen().await;
    let websocket = worker
        .state
        .native_ws
        .clone()
        .with_admission(worker.state.admission.clone());
    for (generation, complete) in [(1, None), (2, Some(true)), (3, Some(false))] {
        worker.writer.reset(generation);
        worker.writer.bound(generation);
        if let Some(complete) = complete {
            worker.writer.carry_set(
                generation,
                complete,
                (!complete).then_some(RecoverySlot::HookBarrierClassification),
            );
        }
        let mut req = request(Method::GET, "/example");
        upgrade(&mut req);
        req.headers_mut()
            .insert("sec-websocket-version", "13".parse().unwrap());
        req.headers_mut().insert(
            "sec-websocket-key",
            "dGhlIHNhbXBsZSBub25jZQ==".parse().unwrap(),
        );
        let (parts, _) = req.into_parts();
        unavailable(
            websocket
                .accept(
                    Request::from_parts(parts.clone(), Body::empty()),
                    EntryMode::Direct,
                    worker.state.target,
                )
                .await,
        )
        .await;
        let browser = websocket
            .accept(
                Request::from_parts(parts, Body::empty()),
                EntryMode::Browser,
                worker.state.target,
            )
            .await;
        assert_eq!(browser.status(), StatusCode::SWITCHING_PROTOCOLS);
    }
    let public_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = public_listener.local_addr().unwrap();
    let serving = tokio::spawn(async move {
        let (stream, peer) = public_listener.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(stream),
                service_fn(move |request: Request<hyper::body::Incoming>| {
                    let websocket = websocket.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            websocket
                                .accept(request.map(Body::new), EntryMode::Browser, peer)
                                .await,
                        )
                    }
                }),
            )
            .with_upgrades()
            .await
            .unwrap();
    });
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut client, response) = tokio_tungstenite::client_async(format!("ws://{address}"), stream)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let message = futures_util::StreamExt::next(&mut client).await;
    assert!(matches!(
        message,
        Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(frame))))
            if u16::from(frame.code) == 1013
    ));
    serving.await.unwrap();
    worker.assert_no_connections();
}

#[tokio::test]
async fn admission_report_persists_across_resets_and_clears_on_open() {
    let worker = Worker::listen().await;
    for generation in [1, 2] {
        worker.writer.reset(generation);
        worker.writer.bound(generation);
        worker.writer.carry_set(
            generation,
            false,
            Some(RecoverySlot::HookBarrierClassification),
        );
    }
    let table = super::routes::RouteTable::new(
        &[&health::HealthFamily],
        &Default::default(),
        &worker.state,
    );
    let door = super::FrontDoor::new(worker.state.clone(), table);
    let report = serde_json::json!({
        "generation": 2,
        "state": "sealed",
        "failing_slot": "hook_barrier_classification",
        "incomplete_generations": 2,
        "opened_worker_live": true,
    });
    let gated =
        unavailable(proxy::forward(&worker.state, request(Method::POST, "/example")).await).await;
    assert_eq!(gated["backend"]["admission"], report);
    let response = door
        .handle(
            request(Method::GET, "/api/health"),
            worker.state.target,
            false,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["gdaemon"]["admission"], report);

    worker.writer.reset(3);
    let response = door
        .handle(
            request(Method::GET, "/api/health"),
            worker.state.target,
            false,
        )
        .await;
    let body = unavailable(response).await;
    assert_eq!(body["gdaemon"]["admission"]["incomplete_generations"], 2);
    worker.writer.bound(3);
    worker.writer.carry_set(3, true, None);
    assert!(worker.writer.slot_ok(3, RecoverySlot::PipelineRecovery));
    assert!(worker.writer.worker_serving(3));
    let response = door
        .handle(
            request(Method::GET, "/api/health"),
            worker.state.target,
            false,
        )
        .await;
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["gdaemon"]["admission"]["incomplete_generations"], 0);
}

#[tokio::test]
async fn python_worker_without_an_admission_watch_can_forward_writes() {
    let mut worker = Worker::listen().await;
    worker.state.admission = None;
    assert_eq!(
        proxy::forward(&worker.state, request(Method::POST, "/example"))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unbound_leg_cannot_finalize_after_its_generation_retires() {
    let (writer, admission) = AdmissionWriter::new();
    let generation = 1;
    writer.reset(generation);
    assert_eq!(admission.snapshot().state, AdmissionState::Unbound);
    let old_leg = super::worker_admission::LegFence::capture(&admission);

    writer.bound(generation);
    assert_eq!(admission.snapshot().state, AdmissionState::Pending);
    writer.reset(generation);
    writer.bound(generation);
    assert_eq!(admission.snapshot().generation, generation);
    assert_eq!(admission.snapshot().state, AdmissionState::Unbound);
    assert!(
        matches!(
            futures_util::poll!(std::pin::pin!(admission.wait_open(generation))),
            Poll::Ready(Err(super::worker_admission::Superseded)),
        ),
        "the watch reports same-generation retirement instead of waiting for open"
    );
    writer.carry_set(generation, true, None);
    assert!(!writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
    assert!(!writer.worker_serving(generation));
    assert!(!old_leg.allows_interaction());

    open(&writer, generation + 1);
    assert!(super::worker_admission::LegFence::capture(&admission).allows_interaction());
    assert!(!old_leg.allows_interaction());
}

#[tokio::test]
async fn new_generation_reset_latches_the_open_generation() {
    let after_reset = reset_latches_open_generation(2).await;
    assert_eq!(after_reset.generation, 2);
    assert_eq!(after_reset.state, AdmissionState::Unbound);
}

#[tokio::test]
async fn same_generation_reset_latches_the_open_generation() {
    let after_reset = reset_latches_open_generation(1).await;
    assert_eq!(after_reset.generation, 1);
    assert_eq!(after_reset.state, AdmissionState::Unbound);
}

async fn reset_latches_open_generation(next_generation: u64) -> super::worker_admission::Admission {
    let (writer, admission) = AdmissionWriter::new();
    let generation = 1;
    let bound = std::time::Duration::from_secs(5);
    open(&writer, generation);
    let old_leg = super::worker_admission::LegFence::capture(&admission);
    assert!(old_leg.allows_interaction());
    let guard = admission.lock_interaction_finalization().await;
    let reset = writer.reset_after_commits(next_generation, tokio::time::Instant::now() + bound);
    tokio::pin!(reset);
    assert_eq!(futures_util::poll!(&mut reset), Poll::Pending);

    let during_reset = admission.snapshot();
    assert_eq!(during_reset.generation, generation);
    assert_eq!(during_reset.state, AdmissionState::Open);
    assert!(during_reset.opened_worker_live);
    assert!(
        !old_leg.allows_interaction(),
        "reset latches the old leg before publishing"
    );
    drop(guard);

    tokio::time::timeout(bound, reset)
        .await
        .expect("reset publishes after the guard is released");
    assert!(
        tokio::time::timeout(bound, admission.wait_open(generation))
            .await
            .expect("the watch resolves after retirement")
            .is_err()
    );
    let after_reset = admission.snapshot();

    if next_generation != generation {
        open(&writer, next_generation);
        assert!(super::worker_admission::LegFence::capture(&admission).allows_interaction());
    }
    after_reset
}
