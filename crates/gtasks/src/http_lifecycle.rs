//! The native lifecycle routes `POST /api/tasks/{id}/release-claim`, `/escalate`,
//! `/de-escalate` and `/reopen` (`tasks_lifecycle_routes.py:153-266`). Each answers the
//! committed task and then publishes its `task_event` frame; a refused publication keeps the
//! write and answers it with a `broadcast` warning, as `broadcast_with_warning` does.
//!
//! A body FastAPI's request validation refuses answers the `Validation` class's 400 with
//! FastAPI's `detail` list unchanged, where Python answers 422
//! (`docs/contracts/domain-errors.md:121-124`).

use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::admission::{Refusal, json_decode_error, json_media_type, json_text};
use gobby_core::family::FramePublisher;
use serde_json::{Map, Value, json};

use super::{Failure, Handles, admitted_task, answer, confined, connect, internal};
use crate::model::isoformat;
use crate::write::WriteError;
use crate::write::claims::release_task_claim;
use crate::write::transitions::{de_escalate_task, escalate_task, reopen_task};

/// One lifecycle write, decoded from its body.
enum Action {
    Release,
    Escalate(String),
    DeEscalate(String),
    Reopen(Option<String>),
}

impl Action {
    fn event(&self) -> &'static str {
        match self {
            Self::Release => "task_claim_released",
            Self::Escalate(_) => "task_escalated",
            Self::DeEscalate(_) => "task_de_escalated",
            Self::Reopen(_) => "task_reopened",
        }
    }
}

pub(super) async fn release_claim(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    answer(transition(&handles, &reference, &parts, Ok(Action::Release)).await)
}

pub(super) async fn escalate(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    bytes: Bytes,
) -> Response<Body> {
    let action = Model::required(&parts.headers, &bytes).and_then(|mut body| {
        let reason = body.text("reason", true)?;
        body.finish(false)?;
        Ok(Action::Escalate(reason.unwrap_or_default()))
    });
    answer(transition(&handles, &reference, &parts, action).await)
}

pub(super) async fn de_escalate(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    bytes: Bytes,
) -> Response<Body> {
    let action = Model::required(&parts.headers, &bytes).and_then(|mut body| {
        let decision = body.text("decision_context", true)?;
        body.finish(true)?;
        Ok(Action::DeEscalate(decision.unwrap_or_default()))
    });
    answer(transition(&handles, &reference, &parts, action).await)
}

pub(super) async fn reopen(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    bytes: Bytes,
) -> Response<Body> {
    let action = Model::optional(&parts.headers, &bytes).and_then(|body| match body {
        None => Ok(Action::Reopen(None)),
        Some(mut body) => {
            let reason = body.text("reason", false)?;
            body.finish(false)?;
            Ok(Action::Reopen(reason))
        }
    });
    answer(transition(&handles, &reference, &parts, action).await)
}

async fn transition(
    handles: &Handles,
    reference: &str,
    parts: &Parts,
    action: Result<Action, Failure>,
) -> Result<Value, Failure> {
    // These routes have no browser scope; the front door refuses a confined cookie first.
    if confined(parts)?.is_some() {
        return Err(Failure::Refused(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("route_not_permitted"),
        )));
    }
    let action = action?;
    // The admission client goes back to the pool before the write takes its own.
    let task_id = {
        let client = connect(&handles.pool).await?;
        let task = admitted_task(&client, parts, reference, StatusCode::BAD_REQUEST).await?;
        super::id(&task).to_owned()
    };
    let pool = handles.pool.as_ref().ok_or(Failure::Unavailable)?;
    let written = match &action {
        Action::Release => release_task_claim(pool, &task_id).await,
        Action::Escalate(reason) => escalate_task(pool, &task_id, reason, None).await,
        Action::DeEscalate(reason) => de_escalate_task(pool, &task_id, reason).await,
        Action::Reopen(reason) => reopen_task(pool, &task_id, reason.as_deref()).await,
    };
    let mut task = written.map_err(refusal)?;
    // The write has committed: with no connection, owners keep their bare ids.
    let tasks = std::slice::from_mut(&mut task);
    match connect(&handles.pool).await {
        Ok(client) => super::add_owner_refs(&client, tasks).await,
        Err(_) => super::owner_refs(None, tasks).await,
    }
    if let Some(publisher) = &handles.publisher
        && publish(publisher.as_ref(), action.event(), &task).is_err()
    {
        tracing::warn!(%task_id, event = action.event(), "Task lifecycle committed but broadcast failed");
        task["warnings"] =
            json!([{"source": "broadcast", "error": "Task event publication failed"}]);
    }
    Ok(task)
}

/// `TaskNotFoundError` is the route's 404 and every `ValueError` its 400.
fn refusal(error: WriteError) -> Failure {
    match error {
        WriteError::NotFound(_) => Failure::value_error(StatusCode::NOT_FOUND, error.to_string()),
        WriteError::Invalid(_) | WriteError::TaskClosed(_) | WriteError::AlreadyEscalated(_) => {
            Failure::value_error(StatusCode::BAD_REQUEST, error.to_string())
        }
        _ => internal(error),
    }
}

/// The `task_event` frame of `broadcast_task` (`websocket/broadcast.py:570-583`).
fn publish(
    publisher: &dyn FramePublisher,
    event: &str,
    task: &Value,
) -> Result<(), gobby_core::family::PublishRefused> {
    let frame = json!({
        "type": "task_event", "event": event, "task_id": task["id"],
        "timestamp": isoformat(SystemTime::now().into()), "task": task,
    });
    publisher.publish_frames(&frame, vec![frame.to_string()])
}

/// A JSON object body checked as the route's Pydantic model checks it. Errors collect in
/// Pydantic's order: declared fields first, then forbidden extras.
struct Model {
    object: Map<String, Value>,
    errors: Vec<Value>,
    declared: Vec<&'static str>,
}

impl Model {
    /// A body the route requires: none answers FastAPI's missing-body error.
    fn required(headers: &HeaderMap, bytes: &[u8]) -> Result<Self, Failure> {
        Self::optional(headers, bytes)?.ok_or_else(|| {
            invalid(vec![json!({
                "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
            })])
        })
    }

    /// A body the route takes as `Model | None = None`: none, or JSON `null`, reads as absent.
    /// As FastAPI's `get_request_handler` reads a body: JSON when the media type is JSON
    /// or absent, else the raw text, which no model accepts; bytes `json.loads` cannot decode
    /// answer its 400.
    fn optional(headers: &HeaderMap, bytes: &[u8]) -> Result<Option<Self>, Failure> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let json = headers
            .get(CONTENT_TYPE)
            .is_none_or(|header| json_media_type(header.as_bytes()));
        let value = if json {
            let text = json_text(bytes).ok_or_else(|| {
                Failure::value_error(
                    StatusCode::BAD_REQUEST,
                    "There was an error parsing the body".to_owned(),
                )
            })?;
            serde_json::from_str(&text).map_err(|refused| {
                // Python reads a few texts serde_json cannot hold, such as a lone surrogate;
                // they have no Python error, so serde_json's own is reported.
                let (at, error) = json_decode_error(&text).map_or_else(
                    || (0, refused.to_string()),
                    |(at, error)| (at, error.to_owned()),
                );
                invalid(vec![json!({
                    "type": "json_invalid", "loc": ["body", at], "msg": "JSON decode error",
                    "input": {}, "ctx": {"error": error},
                })])
            })?
        } else {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        };
        match value {
            Value::Null => Ok(None),
            Value::Object(object) => Ok(Some(Self {
                object,
                errors: Vec::new(),
                declared: Vec::new(),
            })),
            other => Err(invalid(vec![json!({
                "type": "model_attributes_type", "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": other,
            })])),
        }
    }

    /// The string field `name`. A required field that is absent, or a value that is neither a
    /// string nor (when optional) `null`, records Pydantic's error.
    fn text(&mut self, name: &'static str, required: bool) -> Result<Option<String>, Failure> {
        self.declared.push(name);
        match self.object.get(name) {
            Some(Value::String(text)) => return Ok(Some(text.clone())),
            Some(Value::Null) if !required => return Ok(None),
            None if !required => return Ok(None),
            None => self.errors.push(json!({
                "type": "missing", "loc": ["body", name], "msg": "Field required",
                "input": self.object,
            })),
            Some(value) => self.errors.push(json!({
                "type": "string_type", "loc": ["body", name],
                "msg": "Input should be a valid string", "input": value,
            })),
        }
        Ok(None)
    }

    /// Answers the collected errors, adding one `extra_forbidden` per undeclared field when
    /// the model forbids extras.
    fn finish(mut self, forbid_extra: bool) -> Result<(), Failure> {
        if forbid_extra {
            for (name, value) in &self.object {
                if !self.declared.contains(&name.as_str()) {
                    self.errors.push(json!({
                        "type": "extra_forbidden", "loc": ["body", name],
                        "msg": "Extra inputs are not permitted", "input": value,
                    }));
                }
            }
        }
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(invalid(self.errors))
        }
    }
}

/// FastAPI's request-validation `detail`, answered with the `Validation` class's 400.
fn invalid(errors: Vec<Value>) -> Failure {
    Failure::Detail(StatusCode::BAD_REQUEST, Value::Array(errors))
}
