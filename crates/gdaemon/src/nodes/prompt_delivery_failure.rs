//! Dormant hub handling of remote initial prompt-delivery failures.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_agents::capture::{Held, RunTerminal, StopOutcome};
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::termination::{
    RemotePromptFailure, RemotePromptFailureOutcome, settle_remote_prompt_delivery_failure,
};
use gobby_core::admission::{self, Admission, Caller, json_text, py_strip};
use gobby_core::degradation::redact_terminal_output;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use http_body_util::BodyExt;
use serde_json::{json, value::RawValue};
use uuid::Uuid;

use super::HubNodes;
use crate::completion_delivery::RevokeRun;
use crate::node_commands::{
    CONTRACT_VERSION, PromptDeliveryFailureBody, PromptDeliveryFailureResult,
};

pub struct PromptFailureServices<'a> {
    pub pool: &'a Pool,
    pub terminal: &'a dyn RunTerminal,
    pub nodes: Option<&'a HubNodes>,
    pub revoke: Option<&'a RevokeRun>,
    pub completion: &'a dyn CompletionDelivery,
    pub sessions: StatusSink,
    pub held_terminals: &'a [Uuid],
}

/// Replay the remaining effects of a committed remote prompt-delivery failure.
pub async fn replay_held_prompt_failure(
    _services: &PromptFailureServices<'_>,
    _run_id: Uuid,
) -> Result<(), RunReadError> {
    Ok(())
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    request: Request<Body>,
    hub_machine: &str,
    services: Option<&PromptFailureServices<'_>>,
) -> Response {
    let (parts, body) = request.into_parts();
    let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission::of(&parts) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    let Ok(machine_id_parsed) = Uuid::parse_str(machine_id) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if machine_id == hub_machine {
        return detail(StatusCode::FORBIDDEN, "machine_is_local");
    }
    let body = match read_failure(body).await {
        Ok(body) => body,
        Err(code) => return detail(StatusCode::UNPROCESSABLE_ENTITY, code),
    };
    let Ok(run_id) = Uuid::parse_str(&body.run_id) else {
        return detail(StatusCode::NOT_FOUND, "run_not_found");
    };
    let Some(services) = services else {
        return internal_error();
    };

    let reason = failure_reason(&body);
    let failure = RemotePromptFailure {
        machine_id: machine_id_parsed,
        run_id,
        reason: &reason,
        held_terminals: services.held_terminals,
    };
    let outcome =
        settle_remote_prompt_delivery_failure(services.pool, services.sessions.clone(), &failure)
            .await;
    match outcome {
        Ok(RemotePromptFailureOutcome::NotFound) => detail(StatusCode::NOT_FOUND, "run_not_found"),
        Ok(RemotePromptFailureOutcome::Ineligible) => result(false),
        Ok(RemotePromptFailureOutcome::Settled { terminal }) => {
            if let Some(binding) = terminal.as_ref()
                && !matches!(
                    services
                        .terminal
                        .stop(Some(binding), Duration::from_secs(5))
                        .await,
                    Ok(Held::Attempt(StopOutcome::Confirmed) | Held::OtherAttempt)
                )
            {
                tracing::warn!("Remote prompt-delivery failure terminal stop was not confirmed");
            }
            if services
                .completion
                .deliver_completion(CompletionHandoff::Existing {
                    run_id,
                    message: None,
                })
                .await
                .is_err()
            {
                tracing::warn!("Remote prompt-delivery failure completion handoff was refused");
            }
            result(true)
        }
        Err(_) => internal_error(),
    }
}

async fn read_failure(body: Body) -> Result<PromptDeliveryFailureBody, &'static str> {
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
    // The Python JSON decoder retains the last value of repeated keys.
    let value = serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    serde_json::from_value(value).map_err(|_| INVALID_BODY)
}

fn failure_reason(body: &PromptDeliveryFailureBody) -> String {
    const MAX_PANE_CHARS: usize = 1024;
    const TRUNCATED: &str = "[truncated]\n";
    let code = redact_terminal_output(&body.code);
    let detail = redact_terminal_output(&body.detail);
    let pane = redact_terminal_output(body.pane.as_deref().unwrap_or_default());
    let pane = redact_terminal_output(py_strip(&pane));
    let length = pane.chars().count();
    if length == 0 {
        format!("{code}: {detail}\nPane output:\n<unavailable>")
    } else if length > MAX_PANE_CHARS {
        let start = pane
            .char_indices()
            .nth(length - MAX_PANE_CHARS + TRUNCATED.len())
            .map_or(0, |(offset, _)| offset);
        format!(
            "{code}: {detail}\nPane output:\n{TRUNCATED}{}",
            &pane[start..]
        )
    } else {
        format!("{code}: {detail}\nPane output:\n{pane}")
    }
}

fn result(failed: bool) -> Response {
    Json(PromptDeliveryFailureResult { failed }).into_response()
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "detail": code }))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
