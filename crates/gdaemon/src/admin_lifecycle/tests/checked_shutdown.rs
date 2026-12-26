use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use serde_json::{Value, json};

use super::support::{Script, context, key, native_door, peer, ports, request, state};
use super::{FAMILIES, admission, stub_target};
use crate::front_door::worker_admission::AdmissionState;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;

const CHECKED_SHUTDOWN: &str = "/api/admin/shutdown/checked?force=true";
const IDENTITY: &str = "x-gobby-stop-identity";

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
