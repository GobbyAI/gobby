//! The `runtime_signed` route family: `POST /api/runtime/signed-request/nonce` (rulings R22.2,
//! R24).
//!
//! The native twin of `src/gobby/servers/routes/signed_request.py`. It is a family of its own
//! because it becomes native with the two routes that spend its nonces, later than the `runtime`
//! family. It has no Compare stage: a nonce Python issued is in Python's store, so unless this
//! process owns the store the family claims nothing.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use axum::routing::post;
use gobby_core::capability_token::urlsafe_decode;
use gobby_core::family::lifecycle::{Activation, FamilyMode, HookError};
use gobby_core::json::{HTTP, Json, dumps};
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::json;

use crate::config::json_response;
use crate::grant::internal;
use crate::signed;

const NONCE_PATH: &str = "/api/runtime/signed-request/nonce";

/// Python's `_MAX_PAYLOAD_CHARS`.
const MAX_PAYLOAD_CHARS: usize = 4096;

pub struct RuntimeSignedFamily;

pub static RUNTIME_SIGNED: RuntimeSignedFamily = RuntimeSignedFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for RuntimeSignedFamily {
    fn name(&self) -> &'static str {
        "runtime_signed"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/runtime/signed-request"]
    }
    fn router(&self) -> Router<S> {
        Router::new().route(NONCE_PATH, post(issue_nonce))
    }
    fn claims(&self, parts: &Parts) -> bool {
        signed::native_owner() && parts.method == Method::POST && parts.uri.path() == NONCE_PATH
    }
    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        signed::set_native_owner(activation.mode() == FamilyMode::Native);
        Box::pin(async { Ok(()) })
    }
}

/// Issue a single-use nonce bound to the capability payload it was requested for.
async fn issue_nonce(headers: HeaderMap, body: Bytes) -> Response<Body> {
    let payload = match payload(&headers, &body) {
        Ok(payload) => payload,
        Err(refusal) => return *refusal,
    };
    if !is_capability_payload(&payload) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid capability payload"}),
        );
    }
    match signed::requests().issue(&payload) {
        Ok(Some(nonce)) => json_response(StatusCode::OK, json!({"nonce": nonce})),
        Ok(None) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "signed request nonces are exhausted"}),
        ),
        Err(error) => internal(error),
    }
}

fn is_capability_payload(payload: &str) -> bool {
    urlsafe_decode(payload)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .is_some_and(|text| matches!(Json::parse(&text), Ok(Json::Object(_))))
}

/// `NonceRequest` as FastAPI validates it, with its refusals. Other members are ignored.
fn payload(headers: &HeaderMap, body: &[u8]) -> Result<String, Box<Response<Body>>> {
    let text = |value: &str| Json::Str(value.to_owned());
    if body.is_empty() {
        return Err(invalid(
            "missing",
            &["body"],
            "Field required",
            Json::Null,
            None,
        ));
    }
    let body = if is_json(headers) {
        let Ok(body) = std::str::from_utf8(body) else {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                json!({"detail": "There was an error parsing the body"}),
            )));
        };
        // Python also reports where its decoder stopped, and why.
        Json::parse(body).map_err(|_| {
            Box::new(json_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "invalid nonce request"}),
            ))
        })?
    } else {
        Json::Str(String::from_utf8_lossy(body).into_owned())
    };
    let members = match body {
        Json::Null => {
            return Err(invalid(
                "missing",
                &["body"],
                "Field required",
                Json::Null,
                None,
            ));
        }
        Json::Object(members) => members,
        other => {
            return Err(invalid(
                "model_attributes_type",
                &["body"],
                "Input should be a valid dictionary or object to extract fields from",
                other,
                None,
            ));
        }
    };
    let field = ["body", "payload"];
    let Some((_, value)) = members.iter().rev().find(|(name, _)| name == "payload") else {
        return Err(invalid(
            "missing",
            &field,
            "Field required",
            Json::Object(members),
            None,
        ));
    };
    let Json::Str(payload) = value else {
        return Err(invalid(
            "string_type",
            &field,
            "Input should be a valid string",
            value.clone(),
            None,
        ));
    };
    match payload.chars().count() {
        0 => Err(invalid(
            "string_too_short",
            &field,
            "String should have at least 1 character",
            text(payload),
            Some(("min_length", 1)),
        )),
        1..=MAX_PAYLOAD_CHARS => Ok(payload.clone()),
        _ => Err(invalid(
            "string_too_long",
            &field,
            "String should have at most 4096 characters",
            text(payload),
            Some(("max_length", MAX_PAYLOAD_CHARS)),
        )),
    }
}

/// FastAPI reads a body as JSON only under `application/json` or an `application/*+json` type.
fn is_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = value.split(';').next().unwrap_or_default().trim();
    let essence = essence.to_ascii_lowercase();
    essence
        .strip_prefix("application/")
        .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
}

/// FastAPI's 422 for one validation error.
fn invalid(
    kind: &str,
    location: &[&str],
    message: &str,
    input: Json,
    limit: Option<(&str, usize)>,
) -> Box<Response<Body>> {
    let text = |value: &str| Json::Str(value.to_owned());
    let mut error = vec![
        ("type".to_owned(), text(kind)),
        (
            "loc".to_owned(),
            Json::Array(location.iter().copied().map(text).collect()),
        ),
        ("msg".to_owned(), text(message)),
        ("input".to_owned(), input),
    ];
    if let Some((name, limit)) = limit {
        error.push((
            "ctx".to_owned(),
            Json::Object(vec![(name.to_owned(), Json::Int(limit.to_string()))]),
        ));
    }
    let document = Json::Object(vec![(
        "detail".to_owned(),
        Json::Array(vec![Json::Object(error)]),
    )]);
    // A NaN or infinite input has no JSON form, so Python's response fails too.
    let body = match dumps(&document, HTTP) {
        Ok(body) => body,
        Err(error) => return Box::new(internal(error)),
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Box::new(response)
}
