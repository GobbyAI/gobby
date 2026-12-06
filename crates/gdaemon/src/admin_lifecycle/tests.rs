use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use axum::http::header::RETRY_AFTER;
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};

use super::{AdminLifecycleFamily, LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH};
use crate as daemon;
use crate::front_door::FrontDoorState;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState, AdmissionWriter};
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;

// The integration suite also uses these fixtures for admission and contract replay.
#[path = "../../tests/admin_lifecycle/marker_oracle.rs"]
pub(crate) mod marker_oracle;
#[allow(dead_code)]
#[path = "../../tests/admin_lifecycle/support.rs"]
pub(crate) mod support;
use support::{Script, context, native_door, peer, ports, request, state};

const FAMILIES: &[&dyn RouteFamily<FrontDoorState>] = &[&AdminLifecycleFamily];
const ROWS: [&str; 3] = [RESTART_PATH, SHUTDOWN_PATH, LEASE_HANDOFF_PATH];

pub(crate) fn admission(stage: AdmissionState) -> AdmissionHandle {
    let (writer, handle) = AdmissionWriter::new();
    writer.reset(1);
    if stage != AdmissionState::Unbound {
        writer.bound(1);
    }
    if matches!(stage, AdmissionState::Sealed { .. } | AdmissionState::Open) {
        writer.carry_set(1, true, None);
    }
    if stage == AdmissionState::Open {
        assert!(writer.slot_ok(1, RecoverySlot::PipelineRecovery));
    }
    assert_eq!(handle.snapshot().state, stage);
    handle
}

async fn assert_typed_503(state: FrontDoorState, path: &str) {
    assert_request_typed_503(state, request(path).body(Body::empty()).unwrap()).await;
}

async fn assert_request_typed_503(state: FrontDoorState, request: axum::http::Request<Body>) {
    let mut expected = json!({
        "status": "unavailable",
        "backend": {"state": "down", "target": state.target.to_string()}
    });
    if let Some(admission) = &state.admission {
        expected["backend"]["admission"] = admission.snapshot().report();
    }
    let target = request.uri().clone();
    let response = AdminLifecycleFamily
        .serve_claim(&state, peer(), request)
        .await;
    assert!(response.is_err(), "the Rust claim must refuse {target}");
    let response = response.unwrap_err();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "1");
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body, expected);
}

async fn stub_target() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(|| async { StatusCode::ACCEPTED });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    target
}

#[tokio::test]
async fn worker_not_serving_answers_typed_503() {
    let target = stub_target().await;
    for stage in [
        AdmissionState::Unbound,
        AdmissionState::Pending,
        AdmissionState::Sealed { complete: true },
    ] {
        for path in ROWS {
            let (stop, _requests) = StopControl::new();
            let script = Arc::new(Script::default());
            let context = context(
                Path::new(""),
                RunnerMode::Rust,
                Some(ports(script.clone(), stop)),
            );
            let mut state = state(target, context);
            state.admission = Some(admission(stage));
            assert_typed_503(state, path).await;
            assert!(script.managed_requests.lock().unwrap().is_empty());
            assert!(script.cookies.lock().unwrap().is_empty());
        }
    }
}

/// The signed set's shape is the signed verifier's first check, so an incomplete set or a
/// repeated restart flag is refused as signed while the worker is not serving, with no port
/// call.
#[tokio::test]
async fn a_malformed_signed_set_is_rejected_before_the_worker_readiness_check() {
    let target = stub_target().await;
    for uri in [RESTART_PATH, "/api/admin/restart?force=true&force=false"] {
        let (stop, _requests) = StopControl::new();
        let script = Arc::new(Script::default());
        let context = context(
            Path::new(""),
            RunnerMode::Rust,
            Some(ports(script.clone(), stop)),
        );
        let mut state = state(target, context);
        state.admission = Some(admission(AdmissionState::Pending));
        let mut builder = request(uri).header("x-gobby-signed-payload", "payload");
        if uri != RESTART_PATH {
            builder = builder
                .header("x-gobby-signed-nonce", "nonce")
                .header("x-gobby-signed-mac", "mac");
        }
        let response = AdminLifecycleFamily
            .serve_claim(&state, peer(), builder.body(Body::empty()).unwrap())
            .await
            .expect_err("the claim answers");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"error": "Request rejected", "code": "signed_request_rejected"})
        );
        assert!(script.managed_requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn admission_absent_in_rust_mode_answers_typed_503() {
    let target = stub_target().await;
    let (stop, _requests) = StopControl::new();
    let script = Arc::new(Script::default());
    let context = context(Path::new(""), RunnerMode::Rust, Some(ports(script, stop)));
    assert_typed_503(state(target, context), RESTART_PATH).await;
}

#[tokio::test]
async fn ports_extension_missing_in_rust_mode_answers_typed_503() {
    let target = stub_target().await;
    let context = context(Path::new(""), RunnerMode::Rust, None);
    let mut state = state(target, context);
    state.admission = Some(admission(AdmissionState::Open));
    assert_typed_503(state, RESTART_PATH).await;
}

#[tokio::test]
async fn signed_restart_without_ports_answers_typed_503() {
    let target = stub_target().await;
    let context = context(Path::new(""), RunnerMode::Rust, None);
    let mut state = state(target, context);
    state.admission = Some(admission(AdmissionState::Open));
    let request = request(RESTART_PATH)
        .header("x-gobby-signed-payload", "payload")
        .header("x-gobby-signed-nonce", "nonce")
        .header("x-gobby-signed-mac", "mac")
        .body(Body::empty())
        .unwrap();
    assert_request_typed_503(state, request).await;
}

#[tokio::test]
async fn python_mode_still_proxies_admin_lifecycle_requests() {
    use axum::http::header::AUTHORIZATION;
    use support::key;

    let target = stub_target().await;
    let context = context(Path::new(""), RunnerMode::Python, None);
    let door = native_door(state(target, context), FAMILIES);
    for path in ROWS {
        // In Python mode the claim is disabled, so the row is proxied with its key as any
        // other Python row is, and no front-door admission answers it.
        let request = request(path)
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .body(Body::empty())
            .unwrap();
        let response = door.handle(request, peer(), false).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
}

/// A caller with a valid key still gets the typed 503 of a worker that is not serving. Only a
/// caller with no credential is refused first, with 401.
#[tokio::test]
async fn a_valid_key_with_the_worker_down_answers_typed_503() {
    use axum::http::header::AUTHORIZATION;
    use support::key;

    let target = stub_target().await;
    for path in ROWS {
        let (stop, _requests) = StopControl::new();
        let script = Arc::new(Script::default());
        let context = context(Path::new(""), RunnerMode::Rust, Some(ports(script, stop)));
        let mut state = state(target, context);
        let admission = admission(AdmissionState::Pending);
        let expected = json!({
            "status": "unavailable",
            "backend": {
                "state": "down",
                "target": target.to_string(),
                "admission": admission.snapshot().report(),
            }
        });
        state.admission = Some(admission);
        let door = native_door(state, FAMILIES);

        let keyless = request(path).body(Body::empty()).unwrap();
        let refused = door.handle(keyless, peer(), false).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{path}");

        let keyed = request(path)
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .body(Body::empty())
            .unwrap();
        let response = door.handle(keyed, peer(), false).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(response.headers()[RETRY_AFTER], "1", "{path}");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body, expected, "{path}");
    }
}

#[tokio::test]
async fn restart_answers_worker_pid() {
    use axum::http::header::AUTHORIZATION;
    use gobby_core::family::BackendStatus;
    use support::{context_with_backend, key};
    use tokio::sync::watch;

    let home = tempfile::tempdir().unwrap();
    let (stop, mut requests) = StopControl::new();
    let (_status_tx, status) = watch::channel(BackendStatus::Starting { pid: 2718 });
    let mut state = state(
        peer(),
        context_with_backend(
            home.path(),
            RunnerMode::Rust,
            Some(ports(Arc::new(Script::default()), stop)),
            Some(status),
        ),
    );
    state.admission = Some(admission(AdmissionState::Open));
    let response = native_door(state, FAMILIES)
        .handle(
            request(RESTART_PATH)
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .body(Body::empty())
                .unwrap(),
            peer(),
            false,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["backend_pid"], 2718);
    assert!(requests.try_recv().is_some());
}
