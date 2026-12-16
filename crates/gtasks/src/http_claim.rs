//! The native HTTP claim route and its post-commit assignment notification.

use std::sync::Arc;
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use gobby_core::admission::{Refusal, json_text, py_strip};
use gobby_core::domain_error::DomainError;
use gobby_core::family::FramePublisher;
use gobby_core::route_family::BoxFut;
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Failure, Handles, admitted_task, answer, confined, connect, internal};
use crate::model::isoformat;
use crate::write::WriteError;
use crate::write::claims::{Claim, ClaimMode, ClaimPath, claim_task};

/// Delivers an assignment notice after the claim transaction has committed.
pub trait AssignmentNotifier: Send + Sync {
    fn notify<'a>(
        &'a self,
        task: &'a Value,
        recipient: Uuid,
    ) -> BoxFut<'a, Result<(), DomainError>>;
}

/// Install in the family's context to enable the native claim route.
pub struct AssignmentNotifierPort(pub Arc<dyn AssignmentNotifier>);

pub(crate) fn matches(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && path
            .strip_prefix("/api/tasks/")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(task_id, action)| !task_id.is_empty() && action == "claim")
}

pub(super) async fn claim(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    bytes: Bytes,
) -> Response<Body> {
    answer(claim_inner(&handles, &reference, &parts, &bytes).await)
}

async fn claim_inner(
    handles: &Handles,
    reference: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Value, Failure> {
    let notifier = handles.assignment.as_ref().ok_or(Failure::Unavailable)?;
    let (session_ref, mode) = decode(bytes)?;
    // The claim route has no browser scope. Keep this true in an in-process router too.
    if confined(parts)?.is_some() {
        return Err(Failure::Refused(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("route_not_permitted"),
        )));
    }
    let client = connect(&handles.pool).await?;
    let task = admitted_task(&client, parts, reference, StatusCode::NOT_FOUND).await?;
    let task_id = super::id(&task);
    let session = resolve_reference(&client, &session_ref, task["project_id"].as_str())
        .await
        .map_err(|error| match error {
            SessionRefError::Query(cause) => internal(cause),
            other => Failure::value_error(StatusCode::BAD_REQUEST, other.to_string()),
        })?;
    let recipient = session.parse().map_err(internal)?;
    let pool = handles.pool.as_ref().ok_or(Failure::Unavailable)?;
    drop(client);
    let mut task = claim_task(
        pool,
        &Claim {
            task_id,
            session_id: &session,
            mode,
            path: ClaimPath::Http,
            handed: false,
        },
    )
    .await
    .map_err(claim_failure)?;

    if let Ok(client) = connect(&handles.pool).await {
        super::add_owner_refs(&client, std::slice::from_mut(&mut task)).await;
    } else {
        task["owner_session_ref"] = json!({"session_id": session, "ref": session, "source": null});
    }
    let mut warnings = Vec::new();
    if let Err(error) = notifier.0.notify(&task, recipient).await {
        tracing::warn!(%task_id, %recipient, %error, "Claim committed but assignment notice failed");
        warnings.push(json!({"source": "assignment_notification", "error": error.message()}));
    }
    if let Some(publisher) = &handles.publisher
        && publish_claim(publisher.as_ref(), &task).is_err()
    {
        warnings.push(json!({"source": "broadcast", "error": "Task event publication failed"}));
    }
    if !warnings.is_empty() {
        task["warnings"] = json!(warnings);
    }
    Ok(task)
}

fn claim_failure(error: WriteError) -> Failure {
    match error {
        WriteError::NotFound(_) => Failure::value_error(StatusCode::NOT_FOUND, error.to_string()),
        WriteError::Invalid(_)
        | WriteError::TaskClosed(_)
        | WriteError::AlreadyClaimed { .. }
        | WriteError::UnadoptedEdits { .. } => {
            Failure::value_error(StatusCode::BAD_REQUEST, error.to_string())
        }
        _ => internal(error),
    }
}

fn publish_claim(
    publisher: &dyn FramePublisher,
    task: &Value,
) -> Result<(), gobby_core::family::PublishRefused> {
    let event = json!({
        "type": "task_event", "event": "task_claimed", "task_id": task["id"],
        "timestamp": isoformat(SystemTime::now().into()), "task": task,
    });
    publisher.publish_frames(&event, vec![event.to_string()])
}

fn decode(bytes: &[u8]) -> Result<(String, ClaimMode<'static>), Failure> {
    // FastAPI answers these 422; the native route answers the `Validation` class's 400 with
    // the same `detail` list (docs/contracts/domain-errors.md:121-124).
    let invalid = |error| Failure::Detail(StatusCode::BAD_REQUEST, json!([error]));
    if bytes.is_empty() {
        return Err(invalid(json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
        })));
    }
    let body: Value = json_text(bytes)
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(|| {
            invalid(json!({
                "type": "json_invalid", "loc": ["body", 0], "msg": "JSON decode error",
                "input": {}, "ctx": {"error": "Expecting value"},
            }))
        })?;
    if !body.is_object() {
        return Err(invalid(json!({
            "type": "model_attributes_type", "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from", "input": body,
        })));
    }
    let session = match body.get("session_id") {
        Some(Value::String(session)) => session.clone(),
        Some(value) => {
            return Err(invalid(json!({
                "type": "string_type", "loc": ["body", "session_id"],
                "msg": "Input should be a valid string", "input": value,
            })));
        }
        None => {
            return Err(invalid(json!({
                "type": "missing", "loc": ["body", "session_id"], "msg": "Field required", "input": body,
            })));
        }
    };
    let force = body.get("force").map_or(Some(false), force_value).ok_or_else(|| {
        invalid(json!({
            "type": "bool_parsing", "loc": ["body", "force"],
            "msg": "Input should be a valid boolean, unable to interpret input", "input": body["force"],
        }))
    })?;
    let mode = if force {
        ClaimMode::Force
    } else {
        ClaimMode::Guarded
    };
    Ok((session, mode))
}

fn force_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(force) => Some(*force),
        Value::Number(number) if number.as_i64() == Some(0) => Some(false),
        Value::Number(number) if number.as_i64() == Some(1) => Some(true),
        Value::String(text) => match py_strip(text).to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}
