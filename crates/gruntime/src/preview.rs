//! Native `POST /api/config/validation-detection/preview`: how a command classifies under
//! the published active configuration, or under the one in the body. It reads at most the
//! published state and writes nothing. The answers are Python's
//! (`src/gobby/servers/routes/configuration_validation_detection.py`), except that an
//! invalid body's 422 has a fixed text and that a refused configuration's 400 shows the
//! model, locations and reasons without printing submitted values.
//!
//! The body is bounded by axum's default extractor limit of 2 MiB: a larger body answers
//! 413, where Python has no bound.

use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use gobby_core::grant::deployment_token;
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Map, Value, json};

use crate::RuntimeState;
use crate::classifier::{ValidationDetectionConfig, classify_validation_command};
use crate::config::{active_state, json_response, runtime_starting};
use crate::json::dumps;
use crate::prompt_variables::{BodyRefusal, Member, PyJson, loads_body};
use crate::prompts::{declares_json, detail, internal, unhandled};
use crate::validation::{ModelError, validate_model_preview};
use crate::verify::first_difference;

pub(crate) const PATH: &str = "/api/config/validation-detection/preview";
const MODEL: &str = "gobby.config.validation_detection.ValidationDetectionConfig";
const KEY_PREFIX: &str = "validation_detection.";
const ACTION: &str = "preview validation detection";

/// `ValidationDetectionPreviewRequest`.
struct PreviewRequest {
    command: String,
    config: Option<PyJson>,
}

/// Reads the body as FastAPI reads it into the request model.
fn parse(body: &[u8]) -> Result<PreviewRequest, BodyRefusal> {
    let body = loads_body(body)?;
    Ok(PreviewRequest {
        command: match body.member("command") {
            // Python classifies a lone surrogate as it does any other character.
            Member::Text(command) | Member::UnencodableText(command) => command,
            _ => return Err(BodyRefusal::Malformed),
        },
        config: match body.member("config") {
            Member::Absent | Member::Null => None,
            Member::Object(config) => Some(config),
            _ => return Err(BodyRefusal::Malformed),
        },
    })
}

pub(crate) async fn preview(
    State(state): State<Arc<RuntimeState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    respond(&state, &headers, &body).await
}

pub(crate) fn is_preview(parts: &Parts) -> bool {
    parts.method == Method::POST && parts.uri.path() == PATH
}

/// Checks Python's 200, 400 or 422 answer against native's answer to the same request. A
/// native 503 or 500 cannot confirm or refute it, and no other status is checked. The
/// reason is the first differing pointer; a member only Python answered is reported at its
/// object, so no foreign key text enters the reason.
pub(crate) async fn check_proxied(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if !matches!(
        status,
        StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return ProxiedCheck::Skipped;
    }
    let native = respond(state, &parts.headers, request).await;
    let native_status = native.status();
    if matches!(
        native_status,
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::INTERNAL_SERVER_ERROR
    ) {
        return ProxiedCheck::Skipped;
    }
    let Ok(native) = to_bytes(native.into_body(), usize::MAX).await else {
        return ProxiedCheck::Skipped;
    };
    let Ok(native) = serde_json::from_slice::<Value>(&native) else {
        return ProxiedCheck::Skipped;
    };
    let Ok(python) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch(String::new());
    };
    match first_difference(&native, &python, String::new()) {
        Some(pointer) => ProxiedCheck::Mismatch(native_pointer(&native, pointer)),
        None if native_status != status => ProxiedCheck::Mismatch(String::new()),
        None => ProxiedCheck::Verified,
    }
}

/// `pointer`, or its object's pointer when the last member is not native's.
pub(crate) fn native_pointer(native: &Value, pointer: String) -> String {
    match pointer.rsplit_once('/') {
        Some((object, _))
            if native.pointer(&pointer).is_none()
                && native.pointer(object).is_some_and(Value::is_object) =>
        {
            object.to_owned()
        }
        _ => pointer,
    }
}

async fn respond(state: &RuntimeState, headers: &HeaderMap, body: &[u8]) -> Response<Body> {
    let parsed = if declares_json(headers) {
        parse(body)
    } else {
        Err(BodyRefusal::Malformed)
    };
    let request = match parsed {
        Ok(request) => request,
        Err(BodyRefusal::Unreadable) => {
            return detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            );
        }
        Err(BodyRefusal::Malformed) => {
            return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid preview request");
        }
    };
    let config = match &request.config {
        Some(config) => supplied(config),
        None => active(state).await,
    };
    match config {
        Ok(config) => json_response(StatusCode::OK, answer(&request.command, &config)),
        Err(refusal) => *refusal,
    }
}

/// The body's configuration, validated as a configuration PATCH validates it.
fn supplied(config: &PyJson) -> Result<ValidationDetectionConfig, Box<Response<Body>>> {
    // Python's `to_json` raises outside the route's `except`.
    let config = config.to_json().map_err(|error| {
        tracing::error!(target: "gobby.runtime", "failed to {ACTION}: {error}");
        unhandled()
    })?;
    let valid = validate_model_preview(MODEL, &config).map_err(|error| match error {
        ModelError::Invalid(message) => detail(StatusCode::BAD_REQUEST, &message),
        error => internal(ACTION, &error.into()),
    })?;
    serde_json::from_str(&dumps(&valid)).map_err(|error| Box::new(internal(ACTION, &error.into())))
}

/// The published active configuration. Python publishes every key of it, each under its
/// dotted name.
async fn active(state: &RuntimeState) -> Result<ValidationDetectionConfig, Box<Response<Body>>> {
    let pool = state
        .hub()
        .map_err(|error| Box::new(internal(ACTION, &error.into())))?;
    let published = active_state(pool, &deployment_token(&state.home))
        .await
        .map_err(|error| internal(ACTION, &error))?
        .ok_or_else(runtime_starting)?;
    let fields: Map<String, Value> = published
        .document
        .active_values
        .into_iter()
        .filter_map(|(key, value)| Some((key.strip_prefix(KEY_PREFIX)?.to_owned(), value)))
        .collect();
    serde_json::from_value(Value::Object(fields))
        .map_err(|error| Box::new(internal(ACTION, &error.into())))
}

fn answer(command: &str, config: &ValidationDetectionConfig) -> Value {
    match classify_validation_command(command, Some(config)) {
        None => json!({"matched": false}),
        Some(found) => json!({
            "matched": true,
            "matcher_id": found.matcher_id,
            "label": found.label,
            "categories": found.categories,
            "languages": found.languages,
        }),
    }
}
