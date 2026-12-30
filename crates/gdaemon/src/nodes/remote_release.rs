//! Dormant operator release of a held run whose machine is gone (#27386).

use axum::Json;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_agents::remote_release::{
    HeldRunRelease, ReleaseError, ReleaseRefusal, release_held_run,
};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::HubNodes;

pub struct ReleaseServices<'a> {
    pub pool: &'a Pool,
    pub nodes: &'a HubNodes,
    pub sessions: StatusSink,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseBody {
    run_id: Uuid,
    machine_id: Uuid,
    terminal_id: Uuid,
    attempt_generation: i32,
    expected_host_epoch: Option<String>,
    reason: String,
}

/// The name stored for the operator, or `None` for every other caller.
fn operator<'a>(admission: &'a Admission, hub_machine: &str) -> Option<&'a str> {
    match admission {
        Admission::Admitted(Caller::BreakGlass) => Some("break-glass"),
        Admission::Admitted(Caller::Browser { user_id }) => Some(user_id),
        Admission::Admitted(Caller::ApiKey {
            user_id,
            machine_id,
            ..
        }) if machine_id == hub_machine => Some(user_id),
        _ => None,
    }
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    request: Request<Body>,
    hub_machine: &str,
    services: Option<&ReleaseServices<'_>>,
) -> Response {
    let (parts, body) = request.into_parts();
    let Some(by) = operator(admission::of(&parts), hub_machine) else {
        return detail(StatusCode::FORBIDDEN, "operator_required");
    };
    let Some(body) = read_body(body).await else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    };
    let Some(services) = services else {
        return internal_error();
    };
    let release = HeldRunRelease {
        run_id: body.run_id,
        machine_id: body.machine_id,
        terminal_id: body.terminal_id,
        attempt_generation: body.attempt_generation,
        expected_host_epoch: body.expected_host_epoch.as_deref(),
        by,
        reason: body.reason.trim(),
    };
    let connected = || services.nodes.registry.is_connected(body.machine_id);
    match release_held_run(
        services.pool,
        services.sessions.clone(),
        &release,
        connected,
    )
    .await
    {
        Ok(()) => Json(json!({ "released": true })).into_response(),
        Err(ReleaseError::Refused(refusal)) => refused(refusal),
        Err(ReleaseError::Read(error)) => {
            tracing::error!(run_id = %body.run_id, %error, "Held run release failed");
            internal_error()
        }
    }
}

async fn read_body(body: Body) -> Option<ReleaseBody> {
    let bytes = body.collect().await.ok()?.to_bytes();
    let body: ReleaseBody = serde_json::from_slice(&bytes).ok()?;
    (!body.reason.trim().is_empty()).then_some(body)
}

fn refused(refusal: ReleaseRefusal) -> Response {
    let code = match refusal {
        ReleaseRefusal::NotHeld => "remote_run_not_held",
        ReleaseRefusal::Unreadable => "remote_stop_unreadable",
        ReleaseRefusal::Mismatch => "remote_stop_mismatch",
        ReleaseRefusal::MachineConnected => "remote_machine_connected",
        ReleaseRefusal::CredentialsNotRevoked(executions) => {
            return conflict(&json!({
                "detail": "credentials_not_revoked",
                "executions": executions,
            }));
        }
    };
    conflict(&json!({ "detail": code }))
}

fn conflict(body: &Value) -> Response {
    (StatusCode::CONFLICT, Json(body)).into_response()
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "detail": code }))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
