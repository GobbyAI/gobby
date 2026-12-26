use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::RETRY_AFTER;
use axum::http::{Response, StatusCode};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::ports::ManagedVerdict;
use super::{AdminLifecycleFamily, LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH};
use crate as daemon;
use crate::front_door::FrontDoorState;
use crate::front_door::pre_proof::PRE_PROOF_DEADLINE;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState, AdmissionWriter};
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;

// The integration suite also uses these fixtures for admission and contract replay.
#[path = "../../tests/admin_lifecycle/marker_oracle.rs"]
pub(crate) mod marker_oracle;
#[path = "../../tests/admin_lifecycle/seat.rs"]
mod seat;
#[allow(dead_code)]
#[path = "../../tests/admin_lifecycle/support.rs"]
pub(crate) mod support;
use support::{Script, context, native_door, peer, ports, request, state};

mod checked_shutdown;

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
        assert!(writer.worker_serving(1));
    }
    assert_eq!(handle.snapshot().state, stage);
    handle
}

/// The Rust claim's refusal of `path`: its status, Retry-After value and JSON body.
async fn refusal(state: &FrontDoorState, path: &str) -> (StatusCode, String, Value) {
    let response = AdminLifecycleFamily
        .serve_claim(state, peer(), request(path).body(Body::empty()).unwrap())
        .await
        .expect_err("the Rust claim refuses");
    let status = response.status();
    let retry_after = response.headers()[RETRY_AFTER].to_str().unwrap().to_owned();
    let body =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    (status, retry_after, body)
}

/// The typed 503 a Rust-mode claim answers while the worker is not serving: the backend is
/// down at its target, with the admission report when admission is wired.
fn typed_503(state: &FrontDoorState) -> (StatusCode, String, Value) {
    let mut body = json!({
        "status": "unavailable",
        "backend": {"state": "down", "target": state.target.to_string()}
    });
    if let Some(admission) = &state.admission {
        body["backend"]["admission"] = admission.snapshot().report();
    }
    (StatusCode::SERVICE_UNAVAILABLE, "1".to_owned(), body)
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
            let expected = typed_503(&state);
            assert_eq!(refusal(&state, path).await, expected, "{path}");
            assert!(script.managed_requests.lock().unwrap().is_empty());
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

/// Serves a well-formed signed restart whose body is `body`, with the worker serving, and
/// returns the claim's answer, the time it took and the script. The outer bound only turns a
/// read with no deadline into a failure.
async fn serve_signed_body(
    body: Body,
    managed: ManagedVerdict,
) -> (Response<Body>, Duration, Arc<Script>) {
    let (stop, _requests) = StopControl::new();
    let script = Arc::new(Script {
        managed: Ok(managed),
        ..Script::default()
    });
    let context = context(
        Path::new(""),
        RunnerMode::Rust,
        Some(ports(script.clone(), stop)),
    );
    let mut state = state(peer(), context);
    state.admission = Some(admission(AdmissionState::Open));
    let request = request(RESTART_PATH)
        .header("x-gobby-signed-payload", "payload")
        .header("x-gobby-signed-nonce", "nonce")
        .header("x-gobby-signed-mac", "mac")
        .body(body)
        .unwrap();
    let started = Instant::now();
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        AdminLifecycleFamily.serve_claim(&state, peer(), request),
    )
    .await
    .expect("the pre-proof body read ends at its deadline");
    let elapsed = started.elapsed();
    (answer.expect_err("the claim answers"), elapsed, script)
}

/// Asserts the generic signed rejection: 401, the rejection body and no managed port call.
async fn assert_signed_rejection(response: Response<Body>, script: &Script) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"error": "Request rejected", "code": "signed_request_rejected"})
    );
    assert!(script.managed_requests.lock().unwrap().is_empty());
}

/// A signed body under the size cap that sends one frame and then stalls is refused at the
/// pre-proof deadline, and no earlier, with no port call.
#[tokio::test(start_paused = true)]
async fn a_stalled_signed_body_is_refused_at_the_pre_proof_deadline() {
    let frames = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"signed")) })
        .chain(stream::pending());
    let (response, elapsed, script) =
        serve_signed_body(Body::from_stream(frames), ManagedVerdict::Admitted).await;
    assert_eq!(elapsed, PRE_PROOF_DEADLINE);
    assert_signed_rejection(response, &script).await;
}

/// Zero-length frames keep no read open past the deadline: it is one total bound, not a
/// per-frame one.
#[tokio::test(start_paused = true)]
async fn a_signed_body_of_empty_frames_is_refused_at_the_pre_proof_deadline() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let frames = stream::unfold((), |()| async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Some((Ok::<_, Infallible>(Bytes::new()), ()))
    });
    let (response, elapsed, script) =
        serve_signed_body(Body::from_stream(frames), ManagedVerdict::Admitted).await;
    assert_eq!(elapsed, PRE_PROOF_DEADLINE);
    assert_signed_rejection(response, &script).await;
}

/// A prompt signed body is still read whole and reaches the managed port.
#[tokio::test(start_paused = true)]
async fn a_prompt_signed_body_reaches_the_managed_port() {
    let refused = ManagedVerdict::Refused {
        status: StatusCode::UNAUTHORIZED,
        body: json!({"code": "scripted"}),
    };
    let (response, elapsed, script) = serve_signed_body(Body::from("signed-form"), refused).await;
    assert!(elapsed < PRE_PROOF_DEADLINE);
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let requests = script.managed_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, Bytes::from_static(b"signed-form"));
}

#[tokio::test]
async fn admission_absent_in_rust_mode_answers_typed_503() {
    let target = stub_target().await;
    let (stop, _requests) = StopControl::new();
    let script = Arc::new(Script::default());
    let context = context(
        Path::new(""),
        RunnerMode::Rust,
        Some(ports(script.clone(), stop)),
    );
    let (status, retry_after, body) = refusal(&state(target, context), RESTART_PATH).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after, "1");
    assert_eq!(
        body,
        json!({"status": "unavailable", "backend": {"state": "down", "target": target.to_string()}})
    );
    assert!(script.managed_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ports_extension_missing_in_rust_mode_answers_typed_503() {
    let target = stub_target().await;
    let context = context(Path::new(""), RunnerMode::Rust, None);
    let mut state = state(target, context);
    let admission = admission(AdmissionState::Open);
    let report = admission.snapshot().report();
    state.admission = Some(admission);
    let (status, retry_after, body) = refusal(&state, RESTART_PATH).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after, "1");
    assert_eq!(
        body,
        json!({
            "status": "unavailable",
            "backend": {"state": "down", "target": target.to_string(), "admission": report}
        })
    );
}

/// Serves a complete signed restart whose proof is never checked and returns its status,
/// headers and body.
async fn closed_answer(state: &FrontDoorState) -> (StatusCode, Vec<(String, String)>, Value) {
    let request = request(RESTART_PATH)
        .header("x-gobby-signed-payload", "payload")
        .header("x-gobby-signed-nonce", "nonce")
        .header("x-gobby-signed-mac", "mac")
        .body(Body::empty())
        .unwrap();
    let response = AdminLifecycleFamily
        .serve_claim(state, peer(), request)
        .await
        .expect_err("the claim answers");
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    let body =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    (status, headers, body)
}

/// While a signed request's identity is unresolved, missing ports, a running stop and a
/// closed worker all give it one generic closed answer, with no managed call and no change to
/// the stop.
#[tokio::test]
async fn a_complete_unverified_signed_claim_gets_one_generic_closed_answer() {
    let target = stub_target().await;
    let mut answers = Vec::new();

    let mut no_ports = state(target, context(Path::new(""), RunnerMode::Rust, None));
    no_ports.admission = Some(admission(AdmissionState::Open));
    answers.push(closed_answer(&no_ports).await);

    for running_stop in [true, false] {
        let (stop, mut requests) = StopControl::new();
        let script = Arc::new(Script::default());
        let ports = ports(script.clone(), stop.clone());
        let mut door = state(
            target,
            context(Path::new(""), RunnerMode::Rust, Some(ports)),
        );
        let _reservation = running_stop.then(|| stop.begin(Instant::now()).unwrap());
        let readiness = if running_stop {
            AdmissionState::Open
        } else {
            AdmissionState::Pending
        };
        door.admission = Some(admission(readiness));
        answers.push(closed_answer(&door).await);
        assert!(script.managed_requests.lock().unwrap().is_empty());
        assert_eq!(stop.in_progress(), running_stop);
        assert!(requests.try_recv().is_none(), "no stop is committed");
    }

    let (status, _, body) = &answers[0];
    assert_eq!(*status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        *body,
        json!({"error": "Service unavailable", "code": "service_unavailable"})
    );
    assert!(
        answers.iter().all(|answer| *answer == answers[0]),
        "{answers:?}"
    );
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
