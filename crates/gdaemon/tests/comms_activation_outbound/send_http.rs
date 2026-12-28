use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_comms::adapter::AdapterError;
use gobby_comms::send::surfaces::http_router;
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use serde_json::{Value, json};
use tower_service::Service;

use super::fixtures::{Rig, WAIT};
use super::report;

pub(super) fn operator() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "21000000-0000-4000-8000-000000000001".into(),
        machine_id: "21000000-0000-4000-8000-000000000002".into(),
        key_id: "synthetic-key".into(),
    })
}

async fn post(router: &Router, caller: Admission, body: Value) -> Result<(StatusCode, Value)> {
    let mut request = Request::post("/api/comms/send")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body)?))?;
    request.extensions_mut().insert(caller);
    let response = router.clone().as_service().call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn send_http_returns_the_recorded_message_and_accepts_an_operator_sender() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("http-send", "slack", json!({})).await?;
    let router = http_router(Arc::new(rig.sender.clone()));
    let (status, response) = post(
        &router,
        operator(),
        json!({
            "channel_name": channel.name,
            "content": "synthetic HTTP send",
            "session_id": rig.session,
            "metadata": {"platform_destination": "chat-1", "note": "fixture"},
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let row = rig.message(&channel).await?;
    for field in [
        "id",
        "channel_id",
        "session_id",
        "content",
        "platform_message_id",
        "status",
    ] {
        assert_eq!(response[field], row[field], "{field}");
    }
    assert_eq!(row["session_id"], json!(rig.session));
    assert_eq!(row["status"], "sent");
    assert_eq!(rig.peer.count(), 1);
    Ok(())
}

#[tokio::test]
async fn send_http_refuses_unauthorized_callers_before_delivery() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("http-admission", "slack", json!({})).await?;
    let router = http_router(Arc::new(rig.sender.clone()));
    let project = "7c1d2e3f-0000-4000-8000-0000000000c3";
    let mut wrong = Vec::new();
    for (admission, expected, code) in [
        (
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
            Some("missing_auth"),
        ),
        (
            Admission::Admitted(Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: rig.session.to_string(),
                project_id: project.into(),
                machine_id: "21000000-0000-4000-8000-000000000002".into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            })),
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        ),
        (
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "21000000-0000-4000-8000-000000000001".into(),
                project_id: project.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            })),
            StatusCode::FORBIDDEN,
            None,
        ),
    ] {
        let (status, reply) = post(
            &router,
            admission,
            json!({"channel_name": channel.name, "content": "refused"}),
        )
        .await?;
        if status != expected || reply.get("code").and_then(Value::as_str) != code {
            wrong.push(format!(
                "expected {expected} {code:?}, got {status} {reply}"
            ));
        }
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn send_http_refuses_metadata_keys_reserved_by_native_send() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig
        .channel("http-reserved-keys", "slack", json!({}))
        .await?;
    let router = http_router(Arc::new(rig.sender.clone()));
    let mut wrong = Vec::new();
    for key in [
        "agent_channel_id",
        "operator_pending",
        "pending_question_id",
        "attachment_sha256",
        "operator_question",
        "callback_action",
        "callback_project_id",
        "transcript_message_id",
    ] {
        let (status, response) = post(
            &router,
            operator(),
            json!({
                "channel_name": channel.name,
                "content": "refused metadata",
                "metadata": { (key): "synthetic-trusted-value" },
            }),
        )
        .await?;
        if status != StatusCode::BAD_REQUEST
            || response != json!({"detail": "Metadata includes a reserved field"})
        {
            wrong.push(format!(
                "expected fixed 400 for {key}, got {status} {response}"
            ));
        }
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn send_http_distinguishes_missing_invalid_and_failed_delivery() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("http-failed", "slack", json!({})).await?;
    let router = http_router(Arc::new(rig.sender.clone()));
    let (missing, _) = post(
        &router,
        operator(),
        json!({"channel_name": "not-present", "content": "synthetic"}),
    )
    .await?;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    let (invalid, _) = post(
        &router,
        operator(),
        json!({
            "channel_name": channel.name,
            "content": "synthetic",
            "session_id": "00000000-0000-4000-8000-000000000078",
        }),
    )
    .await?;
    assert_eq!(invalid, StatusCode::BAD_REQUEST);
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    rig.peer.script(Err(AdapterError::Transient(
        "synthetic-private-marker".into(),
    )));
    let (failed, response) = post(
        &router,
        operator(),
        json!({
            "channel_name": channel.name,
            "content": "synthetic",
            "metadata": {"platform_destination": "chat-1"},
        }),
    )
    .await?;
    assert_eq!(failed, StatusCode::BAD_GATEWAY);
    assert_eq!(response, json!({"detail": "platform unavailable"}));
    let row = rig.message(&channel).await?;
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error"], "platform unavailable");
    assert_eq!(rig.peer.count(), 1);
    Ok(())
}
