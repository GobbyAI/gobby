//! The JSON request bodies of login, `POST keys` and `keys/bootstrap`, read under a stated
//! limit and validated into FastAPI's answers.
//!
//! Python states no limit (`src/gobby/servers/routes/auth.py:137-138`,
//! `src/gobby/servers/routes/api_keys.py:120-121`, `:155-158`); the native routes state
//! [`AUTH_JSON_BODY_LIMIT`], axum's default value, and refuse a larger body with axum's own
//! 413. FastAPI reads and decodes the body before any dependency runs, so a read or decode
//! failure answers before any credential check, while a schema failure answers after it.

mod decode;
mod fields;
mod scan;
mod value;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::admission::json_media_type;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use uuid::Uuid;

pub use fields::{Fields, Issue};
pub use value::{PyStr, PyValue, UnicodeEncodeError};

use fields::Input;
use scan::ScanError;

/// The most bytes an auth JSON body may hold: 2 MiB, axum's default body limit.
pub const AUTH_JSON_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// FastAPI's answer to a body it read but could not decode (`fastapi/routing.py:445-449`).
const PARSE_ERROR_BODY: &str = r#"{"detail":"There was an error parsing the body"}"#;

/// gobby's global handler's answer to an unhandled exception
/// (`src/gobby/servers/exception_handlers.py:135-145`), which is what Python answers when
/// a validation error's input cannot be rendered.
const SERVER_ERROR_BODY: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;

/// A body as FastAPI hands it to validation once it is read and decoded.
pub struct RequestBody {
    content: Content,
}

impl std::fmt::Debug for RequestBody {
    /// Names the type only: the content may hold a password and nest as deep as it is long.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestBody").finish_non_exhaustive()
    }
}

enum Content {
    /// An empty body, or JSON `null`: FastAPI passes `None`.
    Absent,
    /// A body FastAPI does not decode as JSON for its content type: the raw bytes.
    Raw(Vec<u8>),
    /// The decoded JSON value.
    Json(PyValue),
}

/// Read `body` under [`AUTH_JSON_BODY_LIMIT`] and decode it as FastAPI decodes it for the
/// content type in `headers`.
///
/// # Errors
///
/// The answer to send instead: 413 over the limit, 400 on a failed read, 422 or 400 on a
/// body FastAPI cannot decode.
pub async fn read_request_body(
    headers: &HeaderMap,
    body: Body,
) -> Result<RequestBody, Box<Response>> {
    let bytes = match Limited::new(body, AUTH_JSON_BODY_LIMIT).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => return Err(Box::new(buffer_refusal(error.as_ref()))),
    };
    if bytes.is_empty() {
        return Ok(RequestBody {
            content: Content::Absent,
        });
    }
    // FastAPI decodes JSON only for an application `json` or `+json` media type; with
    // no content type it keeps the bytes, as its strict content type default does.
    let is_json = headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| !value.is_empty() && json_media_type(value.as_bytes()));
    if !is_json {
        return Ok(RequestBody {
            content: Content::Raw(bytes.to_vec()),
        });
    }
    let Some(text) = decode::code_points(&bytes) else {
        return Err(Box::new(json_answer(
            StatusCode::BAD_REQUEST,
            PARSE_ERROR_BODY.to_owned(),
        )));
    };
    match scan::loads(&text) {
        Ok(PyValue::None) => Ok(RequestBody {
            content: Content::Absent,
        }),
        Ok(value) => Ok(RequestBody {
            content: Content::Json(value),
        }),
        Err(ScanError::Decode { msg, pos }) => Err(Box::new(json_invalid(msg, pos))),
        Err(ScanError::Other) => Err(Box::new(json_answer(
            StatusCode::BAD_REQUEST,
            PARSE_ERROR_BODY.to_owned(),
        ))),
    }
}

/// axum's buffering rejection for `error`: 413 when the limit stopped the read, 400
/// otherwise, each with `Failed to buffer the request body: <error>` as plain text.
fn buffer_refusal(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Response {
    let status = if error.is::<LengthLimitError>() {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        format!("Failed to buffer the request body: {error}"),
    )
        .into_response()
}

/// FastAPI's 422 for a `JSONDecodeError` (`fastapi/routing.py:427-441`).
fn json_invalid(msg: &str, pos: usize) -> Response {
    let mut out = String::from(r#"{"detail":[{"type":"json_invalid","loc":["body","#);
    out.push_str(&pos.to_string());
    out.push_str(r#"],"msg":"JSON decode error","input":{},"ctx":{"error":"#);
    value::render_str(msg, &mut out);
    out.push_str("}}]}");
    json_answer(StatusCode::UNPROCESSABLE_ENTITY, out)
}

fn json_answer(status: StatusCode, body: String) -> Response {
    let mut response = (status, body).into_response();
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// FastAPI's 422 listing `issues`, or the server error when Python could not render it.
fn validation_failure(issues: &[Issue<'_>]) -> Response {
    let mut out = String::from(r#"{"detail":["#);
    for (index, issue) in issues.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        if issue.render(&mut out).is_err() {
            return server_error();
        }
    }
    out.push_str("]}");
    json_answer(StatusCode::UNPROCESSABLE_ENTITY, out)
}

fn server_error() -> Response {
    json_answer(
        StatusCode::INTERNAL_SERVER_ERROR,
        SERVER_ERROR_BODY.to_owned(),
    )
}

impl RequestBody {
    /// Validate this body into `M` as pydantic validates the Python model.
    ///
    /// # Errors
    ///
    /// FastAPI's 422 `{"detail":[...]}` answer listing every failed field.
    pub fn validate<M: RequestModel>(&self) -> Result<M, Box<Response>> {
        let fail = |issue: Issue<'_>| Box::new(validation_failure(&[issue]));
        let input = match &self.content {
            Content::Absent => return Err(fail(Issue::missing_body())),
            // `jsonable_encoder` decodes the bytes it echoes as strict UTF-8.
            Content::Raw(bytes) => {
                return Err(match std::str::from_utf8(bytes) {
                    Ok(text) => fail(Issue::not_a_mapping(Input::Text(text))),
                    Err(_) => Box::new(server_error()),
                });
            }
            Content::Json(value) => value,
        };
        let PyValue::Dict(entries) = input else {
            return Err(fail(Issue::not_a_mapping(Input::Body(input))));
        };
        let mut fields = Fields::new(input, entries);
        match M::from_fields(&mut fields) {
            Some(model) if fields.issues.is_empty() => Ok(model),
            _ => Err(Box::new(validation_failure(&fields.issues))),
        }
    }
}

/// A request model with Python's pydantic fields.
pub trait RequestModel: Sized {
    /// The model from `fields`, read in the Python model's field order, or `None` once
    /// any field has recorded its error.
    fn from_fields(fields: &mut Fields<'_>) -> Option<Self>;
}

/// `LoginRequest` (`src/gobby/servers/routes/auth.py:86-91`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginRequest {
    pub email: PyStr,
    pub password: PyStr,
    pub remember_me: bool,
}

/// `MintKeyRequest` (`src/gobby/servers/routes/api_keys.py:63-64`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintKeyRequest {
    pub label: String,
}

/// `BootstrapKeyRequest` (`src/gobby/servers/routes/api_keys.py:54-60`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapKeyRequest {
    pub email: PyStr,
    pub password: PyStr,
    pub machine_id: Uuid,
    pub hostname: Option<PyStr>,
    pub os: Option<PyStr>,
    pub label: String,
}

impl RequestModel for LoginRequest {
    fn from_fields(fields: &mut Fields<'_>) -> Option<Self> {
        let email = fields.string("email");
        let password = fields.string("password");
        let remember_me = fields.boolean("remember_me", false);
        Some(Self {
            email: email?,
            password: password?,
            remember_me: remember_me?,
        })
    }
}

impl RequestModel for MintKeyRequest {
    fn from_fields(fields: &mut Fields<'_>) -> Option<Self> {
        let label = fields.non_empty_string("label");
        Some(Self { label: label? })
    }
}

impl RequestModel for BootstrapKeyRequest {
    fn from_fields(fields: &mut Fields<'_>) -> Option<Self> {
        let email = fields.string("email");
        let password = fields.string("password");
        let machine_id = fields.uuid("machine_id");
        let hostname = fields.optional_string("hostname");
        let os = fields.optional_string("os");
        let label = fields.non_empty_string("label");
        Some(Self {
            email: email?,
            password: password?,
            machine_id: machine_id?,
            hostname: hostname?,
            os: os?,
            label: label?,
        })
    }
}
