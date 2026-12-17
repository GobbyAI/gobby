//! Dormant hub handler for remote run termination.

use std::collections::BTreeMap;

use axum::Json;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use gobby_agents::capture::RunTerminal;
use gobby_agents::remote_termination::{
    RemoteCheckpoint, RemoteTermination, RemoteTerminationOutcome, terminate_remote,
};
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::admission::{self, Admission, Caller, json_text};
use gobby_core::degradation::redact_terminal_output;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use http_body_util::BodyExt;
use serde_json::{json, value::RawValue};
use uuid::Uuid;

use super::reported_panes::ReportedPaneStore;
use super::terminate_verdict::{classify_redacted, termination_tail};
use crate::node_commands::{CONTRACT_VERSION, TerminateBody, TerminateResult};

pub struct TerminateRunServices<'a> {
    pub pool: &'a Pool,
    pub terminal: Option<&'a dyn RunTerminal>,
    pub completion: Option<&'a dyn CompletionDelivery>,
    pub sessions: StatusSink,
    pub panes: &'a ReportedPaneStore,
    pub held_terminals: &'a [Uuid],
    pub init_timeout_seconds: u64,
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    request: Request<Body>,
    hub_machine: &str,
    services: Option<&TerminateRunServices<'_>>,
) -> Response {
    let (parts, body) = request.into_parts();
    let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission::of(&parts) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    let Ok(machine) = Uuid::parse_str(machine_id) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if Uuid::parse_str(hub_machine).ok() == Some(machine) {
        return detail(StatusCode::FORBIDDEN, "machine_is_local");
    }
    let body = match read_termination(body).await {
        Ok(body) => body,
        Err(code) => return detail(StatusCode::UNPROCESSABLE_ENTITY, code),
    };
    let Ok(run_id) = Uuid::parse_str(&body.run_id) else {
        return detail(StatusCode::NOT_FOUND, "run_not_found");
    };
    let Some(services) = services else {
        return detail(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    };
    let reason_detail = redact_terminal_output(&body.detail);
    let pane = redact_terminal_output(&body.pane_tail);
    let request = RemoteTermination {
        machine_id: machine,
        run_id,
        terminal: services.terminal,
        completion: services.completion,
        held_terminals: services.held_terminals,
        checkpoint: body.checkpoint.as_ref().map(|checkpoint| RemoteCheckpoint {
            ref_name: &checkpoint.ref_name,
            commit_sha: &checkpoint.commit_sha,
            parent_sha: &checkpoint.parent_sha,
            files_changed: checkpoint.files_changed,
            message: &checkpoint.message,
        }),
    };
    let outcome = terminate_remote(
        services.pool,
        services.sessions.clone(),
        &request,
        |run, session| {
            classify_redacted(
                body.cause,
                &reason_detail,
                &pane,
                run,
                session,
                Utc::now(),
                services.init_timeout_seconds,
            )
        },
        |terminal_id| {
            services.panes.record_tail(
                &terminal_id.to_string(),
                &machine.to_string(),
                &run_id.to_string(),
                termination_tail(&pane).to_owned(),
            )
        },
    )
    .await;
    match outcome {
        Ok(RemoteTerminationOutcome::NotFound) => detail(StatusCode::NOT_FOUND, "run_not_found"),
        Ok(RemoteTerminationOutcome::DoNothing) => result(false, false),
        Ok(RemoteTerminationOutcome::Retry) => result(false, true),
        Ok(RemoteTerminationOutcome::Terminated) => result(true, false),
        Err(
            gobby_agents::capture::StopFailure::Storage(_)
            | gobby_agents::capture::StopFailure::Ending(_),
        ) => {
            tracing::warn!(%run_id, "remote_termination_storage_failed");
            detail(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
        Err(_) => {
            tracing::warn!(%run_id, "remote_termination_unconfirmed");
            result(false, true)
        }
    }
}

async fn read_termination(body: Body) -> Result<TerminateBody, &'static str> {
    const INVALID_BODY: &str = "invalid_body";
    let bytes = body.collect().await.map_err(|_| INVALID_BODY)?.to_bytes();
    let text = json_text(&bytes).ok_or(INVALID_BODY)?;
    let members: BTreeMap<String, &RawValue> =
        serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    let version = members.get("v").ok_or(INVALID_BODY)?.get();
    let digits = version.strip_prefix('-').unwrap_or(version);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID_BODY);
    }
    if version.parse::<u64>().ok() != Some(CONTRACT_VERSION) {
        return Err("unsupported_version");
    }
    // As in the Python JSON decoder, the final value of a repeated field wins.
    let value = serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    serde_json::from_value(value).map_err(|_| INVALID_BODY)
}

fn result(terminated: bool, retry: bool) -> Response {
    Json(TerminateResult { terminated, retry }).into_response()
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "detail": code }))).into_response()
}
