//! A request body read as FastAPI's `get_request_handler` reads it, for every Tasks route that
//! binds a Pydantic body model. A refusal answers the `Validation` class's 400 with FastAPI's
//! `detail` list unchanged, where Python answers 422 (`docs/contracts/domain-errors.md:121-124`).

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use gobby_core::admission::{json_decode_error, json_media_type, json_text};
use serde_json::{Map, Value, json};

use super::Failure;

/// A body the route requires: none, or JSON `null`, answers FastAPI's missing-body error.
pub(super) fn required(headers: &HeaderMap, bytes: &[u8]) -> Result<Map<String, Value>, Failure> {
    optional(headers, bytes)?.ok_or_else(|| {
        invalid(vec![json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
        })])
    })
}

/// A body the route takes as `Model | None = None`: none, or JSON `null`, reads as absent.
/// The bytes are JSON when the media type is JSON or absent, else the raw text, which no model
/// accepts; bytes `json.loads` cannot decode answer its 400.
pub(super) fn optional(
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<Option<Map<String, Value>>, Failure> {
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
            // Python reads a few texts serde_json cannot hold, such as a lone surrogate or a
            // number out of f64's range; they have no Python error, so serde_json's own is
            // reported at position 0.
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
        Value::Object(object) => Ok(Some(object)),
        other => Err(invalid(vec![json!({
            "type": "model_attributes_type", "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from",
            "input": other,
        })])),
    }
}

/// FastAPI's request-validation `detail`, answered with the `Validation` class's 400.
pub(super) fn invalid(errors: Vec<Value>) -> Failure {
    Failure::Detail(StatusCode::BAD_REQUEST, Value::Array(errors))
}
