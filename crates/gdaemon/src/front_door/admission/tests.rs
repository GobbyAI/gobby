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
use crate::front_door::admission::{AdmissionState, AdmissionWriter};
use gobby_core::recovery_step::RecoverySlot;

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
    assert_eq!(handle.snapshot().state, AdmissionState::Open);
    assert!(handle.is_open());
    assert!(handle.wait_open(2).await.is_ok());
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
async fn worker_admission_blocks_dispatch_posts_until_the_first_hold() {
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
    worker.assert_no_connections();
    assert_eq!(worker.writes.load(Ordering::SeqCst), 0);
    assert!(worker.writer.slot_ok(1, RecoverySlot::DeadHandoffResume));
    assert_eq!(
        door.handle(request(Method::POST, paths[0]), worker.state.target, false)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(worker.writes.load(Ordering::SeqCst), 1);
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
