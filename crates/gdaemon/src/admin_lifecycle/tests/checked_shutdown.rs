use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use futures_util::future::BoxFuture;
use gobby_core::pid_file::{PidFileClaim, Role, claim_pid_file, read_checked_daemon};
use serde_json::{Value, json};

use super::seat::{seat_bearer, with_credentials};
use super::support::{Script, context, key, native_door, peer, ports, request, state};
use super::{FAMILIES, admission, stub_target};
use crate::admin_lifecycle::admission::Caller;
use crate::admin_lifecycle::ports::{GuardRefusal, HandoffGuard, HandoffGuardPort};
use crate::admin_lifecycle::{checked, handlers};
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;

const CHECKED_SHUTDOWN: &str = "/api/admin/shutdown/checked?force=true";
const IDENTITY: &str = "x-gobby-stop-identity";

#[tokio::test]
async fn authenticated_current_identity_can_start_checked_shutdown() -> anyhow::Result<()> {
    for (path, force) in [
        ("/api/admin/shutdown/checked", false),
        (CHECKED_SHUTDOWN, true),
    ] {
        let home = tempfile::tempdir()?;
        let pid_file = home.path().join("gobby.pid");
        let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("claim daemon PID file")?;
        let identity = read_checked_daemon(&pid_file)?.context("read daemon identity")?;
        let (stop, mut requests) = StopControl::new();
        let script = Arc::new(Script::default());
        let mut state = state(
            stub_target().await,
            context(
                home.path(),
                RunnerMode::Rust,
                Some(ports(script.clone(), stop)),
            ),
        );
        state.admission = Some(admission(AdmissionState::Open));
        let response = native_door(state, FAMILIES)
            .handle(
                request(path)
                    .header(AUTHORIZATION, format!("Bearer {}", key()))
                    .header(IDENTITY, serde_json::to_string(&identity)?)
                    .body(Body::empty())?,
                peer(),
                false,
            )
            .await;

        assert_eq!(response.status(), StatusCode::OK, "force={force}");
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["status"], "shutting_down");
        assert!(requests.try_recv().is_some());
        assert_eq!(
            script.handoff_calls.load(Ordering::Relaxed),
            usize::from(!force),
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_valid_agent_bearer_cannot_authorize_checked_shutdown() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("claim daemon PID file")?;
    let identity = read_checked_daemon(&pid_file)?.context("read daemon identity")?;
    let (stop, mut requests) = StopControl::new();
    let mut state = with_credentials(
        state(
            stub_target().await,
            context(
                home.path(),
                RunnerMode::Rust,
                Some(ports(Arc::new(Script::default()), stop)),
            ),
        ),
        home.path(),
    );
    state.admission = Some(admission(AdmissionState::Open));
    let response = native_door(state, FAMILIES)
        .handle(
            seat_bearer(request(CHECKED_SHUTDOWN))
                .header(IDENTITY, serde_json::to_string(&identity)?)
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;

    // Shared admission verifies the token and refuses routes outside the seat's scope.
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["code"], "route_not_permitted");
    assert!(body.get("daemon_identity").is_none());
    assert!(requests.try_recv().is_none());
    Ok(())
}

#[tokio::test]
async fn authenticated_worker_down_response_proves_the_current_identity() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("claim daemon PID file")?;
    let identity = read_checked_daemon(&pid_file)?.context("read daemon identity")?;
    let (stop, mut requests) = StopControl::new();
    let target = stub_target().await;
    let mut state = state(
        target,
        context(
            home.path(),
            RunnerMode::Rust,
            Some(ports(Arc::new(Script::default()), stop)),
        ),
    );
    let admission = admission(AdmissionState::Unbound);
    let expected = json!({
        "status": "unavailable",
        "backend": {
            "state": "down",
            "target": target.to_string(),
            "admission": admission.snapshot().report(),
        },
        "daemon_identity": identity,
    });
    state.admission = Some(admission);
    let response = native_door(state, FAMILIES)
        .handle(
            request(CHECKED_SHUTDOWN)
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .header(IDENTITY, serde_json::to_string(&identity)?)
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "1");
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body, expected);
    assert!(requests.try_recv().is_none());
    Ok(())
}

struct ReplaceDuringGuard {
    pid_file: PathBuf,
    claim: Mutex<Option<PidFileClaim>>,
    delegate: Arc<Script>,
}

impl HandoffGuardPort for ReplaceDuringGuard {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        let mut slot = self.claim.lock().unwrap();
        drop(slot.take().expect("handoff guard invoked once"));
        *slot = Some(
            claim_pid_file(&self.pid_file, Role::Daemon)
                .expect("reclaim PID file")
                .expect("replacement claim"),
        );
        self.delegate.try_guard(machine_id)
    }
}

#[tokio::test]
async fn generation_replaced_during_preflight_refuses_shutdown() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let claim = claim_pid_file(&pid_file, Role::Daemon)?.context("claim daemon PID file")?;
    let identity = read_checked_daemon(&pid_file)?.context("read daemon identity")?;
    let (stop, mut requests) = StopControl::new();
    let script = Arc::new(Script::default());
    let mut lifecycle = ports(script.clone(), stop);
    let replacement = Arc::new(ReplaceDuringGuard {
        pid_file: pid_file.clone(),
        claim: Mutex::new(Some(claim)),
        delegate: script,
    });
    lifecycle.handoff = replacement.clone();
    let mut state = state(
        stub_target().await,
        context(home.path(), RunnerMode::Rust, Some(lifecycle)),
    );
    state.admission = Some(admission(AdmissionState::Open));
    let response = native_door(state, FAMILIES)
        .handle(
            request("/api/admin/shutdown/checked")
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .header(IDENTITY, serde_json::to_string(&identity)?)
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["status"], "stop_identity_mismatch");
    let successor = read_checked_daemon(&pid_file)?.context("read replacement identity")?;
    assert_ne!(successor.generation, identity.generation);
    assert!(requests.try_recv().is_none());
    Ok(())
}

#[tokio::test]
async fn force_rechecks_the_admitted_generation_before_effect() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let claim = claim_pid_file(&pid_file, Role::Daemon)?.context("claim daemon PID file")?;
    let identity = read_checked_daemon(&pid_file)?.context("read daemon identity")?;
    let (stop, mut requests) = StopControl::new();
    let admitted = stop.admitted_under();
    let script = Arc::new(Script::default());
    let lifecycle = ports(script.clone(), stop);
    let state = state(
        stub_target().await,
        context(home.path(), RunnerMode::Rust, None),
    );
    let observed = checked::require_current(&state, &identity)
        .map_err(|response| anyhow::anyhow!("admitting original claim: {}", response.status()))?;
    drop(claim);
    let _replacement = claim_pid_file(&pid_file, Role::Daemon)?.context("replace daemon claim")?;
    let successor = read_checked_daemon(&pid_file)?.context("read replacement identity")?;
    assert_ne!(successor.generation, observed.generation);

    let (parts, _) = request(CHECKED_SHUTDOWN).body(Body::empty())?.into_parts();
    let response = handlers::shutdown(
        &state,
        &lifecycle,
        &parts,
        &Caller::ApiKey(HeaderMap::new()),
        admitted,
        Some(&observed),
    )
    .await
    .expect_err("forced shutdown must refuse a replaced claim");

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body, json!({"status": "stop_identity_mismatch"}));
    assert_eq!(script.handoff_calls.load(Ordering::Relaxed), 0);
    assert!(requests.try_recv().is_none());
    Ok(())
}

#[tokio::test]
async fn a_missing_identity_cannot_authorize_checked_shutdown() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (stop, mut requests) = StopControl::new();
    let mut state = state(
        stub_target().await,
        context(
            home.path(),
            RunnerMode::Rust,
            Some(ports(Arc::new(Script::default()), stop)),
        ),
    );
    state.admission = Some(admission(AdmissionState::Open));

    let response = native_door(state, FAMILIES)
        .handle(
            request(CHECKED_SHUTDOWN)
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;

    assert!(requests.try_recv().is_none());
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["status"], "invalid_stop_identity");
    Ok(())
}

#[tokio::test]
async fn an_unverified_identity_cannot_get_a_fallback_eligible_503() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (stop, mut requests) = StopControl::new();
    let mut state = state(
        stub_target().await,
        context(
            home.path(),
            RunnerMode::Rust,
            Some(ports(Arc::new(Script::default()), stop)),
        ),
    );
    state.admission = Some(admission(AdmissionState::Unbound));
    let identity = json!({
        "pid": std::process::id(),
        "boot_id": "fixture-boot",
        "generation": "1",
        "birth_time_bits": 1,
    })
    .to_string();
    let door = native_door(state, FAMILIES);
    let unauthenticated = door
        .handle(
            request(CHECKED_SHUTDOWN)
                .header(IDENTITY, identity.as_str())
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&to_bytes(unauthenticated.into_body(), 4096).await?)?;
    assert!(body.get("daemon_identity").is_none());
    assert!(requests.try_recv().is_none());

    let response = door
        .handle(
            request(CHECKED_SHUTDOWN)
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .header(IDENTITY, identity)
                .body(Body::empty())?,
            peer(),
            false,
        )
        .await;

    assert!(requests.try_recv().is_none());
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["status"], "stop_identity_mismatch");
    assert!(body.get("daemon_identity").is_none());
    Ok(())
}
