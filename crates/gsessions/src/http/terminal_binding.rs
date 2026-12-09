//! Attaches a native terminal the operator selected to a Codex session, ported from Python's
//! `routes/sessions/terminal_binding.py`. Only the operator's recovery key admits it.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::postgres_pool::TransactionError;
use serde_json::{Value, json};
use uuid::Uuid;

use super::mutations::{PREFIX, body_fields, body_value, error, unavailable, unprocessable};
use super::{admit, detail, internal_error, json_response};
use crate::family::SessionsHost;
use crate::refs::resolve_session_ref;

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new().route(
        "/api/sessions/{session_ref}/native-terminal-binding",
        post(attach::<S>),
    )
}

pub(super) fn claims(parts: &Parts) -> bool {
    let action = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'));
    parts.method == Method::POST
        && matches!(action, Some((_, "native-terminal-binding")))
        // Python admits a confined browser to reads only, through its own route list.
        && !matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        )
}

/// The body as Python's `NativeTerminalBindingRequest`, or FastAPI's list of errors.
fn selected_terminal(body: Value) -> Result<Uuid, Vec<Value>> {
    let body = body_fields(body)?;
    let loc = json!(["body", "terminal_id"]);
    let terminal = match body.get("terminal_id") {
        None => {
            let input = Value::Object(body.clone());
            Err(error("missing", loc, "Field required", &input))
        }
        Some(Value::String(text)) => Uuid::try_parse(text).map_err(|invalid| {
            // Pydantic reports the text of this same parser.
            let invalid = invalid.to_string();
            let message = format!("Input should be a valid UUID, {invalid}");
            let mut refused = error("uuid_parsing", loc, &message, &body["terminal_id"]);
            refused["ctx"] = json!({"error": invalid});
            refused
        }),
        Some(other) => Err(error(
            "uuid_type",
            loc,
            "UUID input should be a string, bytes or UUID object",
            other,
        )),
    };
    let extra = body
        .iter()
        .filter(|(name, _)| *name != "terminal_id")
        .map(|(name, value)| {
            let loc = json!(["body", name]);
            let message = "Extra inputs are not permitted";
            error("extra_forbidden", loc, message, value)
        });
    let errors: Vec<Value> = terminal
        .as_ref()
        .err()
        .cloned()
        .into_iter()
        .chain(extra)
        .collect();
    match terminal {
        Ok(terminal) if errors.is_empty() => Ok(terminal),
        _ => Err(errors),
    }
}

async fn attach<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    attach_answer(&host, &reference, &parts, body)
        .await
        .unwrap_or_else(|refused| *refused)
}

async fn attach_answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
    body: Body,
) -> Result<Response<Body>, Box<Response<Body>>> {
    admit(admission::of(parts)).map_err(Refusal::into_response)?;
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    let terminal_id = body_value(&parts.headers, &bytes)
        .and_then(|body| selected_terminal(body).map_err(unprocessable))
        .map_err(|(status, body)| json_response(status, &body))?;
    if !host.presents_recovery_key(parts) {
        return Err(Box::new(detail(
            StatusCode::FORBIDDEN,
            "Local operator recovery key required",
        )));
    }
    let services = host.session_services().ok_or_else(unavailable)?;
    let repair = services.terminal_repair().ok_or_else(unavailable)?;
    let found = services
        .pool()
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let found = resolve_session_ref(tx, reference, None).await?;
            let id = match found.or_python_error(reference, None) {
                Ok(id) => id,
                Err(error) => return Ok(Err(error)),
            };
            let row = tx
                .query_opt("SELECT source FROM sessions WHERE id = $1", &[&id])
                .await?;
            Ok(row
                .map(|row| (id, row.get::<_, String>(0)))
                .ok_or_else(|| "Session not found".to_owned()))
        })
        .await
        .map_err(|_| internal_error())?;
    let (session_id, source) = found.map_err(|error| detail(StatusCode::NOT_FOUND, &error))?;
    if source != "codex" {
        return Err(Box::new(detail(
            StatusCode::BAD_REQUEST,
            "Native repair requires a Codex session",
        )));
    }
    let binding = repair
        .0
        .repair(session_id, terminal_id)
        .await
        .map_err(|_| internal_error())?;
    Ok(json_response(
        StatusCode::OK,
        &json!({"session_id": session_id, "terminal_binding": binding}),
    ))
}
