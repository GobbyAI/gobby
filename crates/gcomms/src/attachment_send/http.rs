//! `POST /api/comms/attachment` (`src/gobby/servers/routes/communications.py`,
//! `send_attachment`): caller-supplied text sent as a `.txt` or `.log` document. No host path
//! is read.
//!
//! The route is dormant: [`attachment_router`] is not mounted by the family, whose prefixes do
//! not name it, so Python answers the row until the cut.
//!
//! Order, as Python's: the caller's admission (agents 401, in-process and daemon-owned work
//! 403, as the message list admits); the body (FastAPI's 422); no send owner, 503
//! [`super::MANAGER_UNAVAILABLE`]; a filename that is not bare, 400 [`BAD_FILENAME`]; content
//! over the cap ([`super::attachment_cap`], measured in UTF-8 bytes, so exactly the cap
//! passes), 413 `content exceeds <cap> bytes`; then the content is written to
//! `<private temp dir named gobby-comms-*>/<filename>`, sent as `text/plain` with the caption
//! and no session or metadata, and the temp dir is removed on every path. A
//! `ChannelNotFoundError` answers 404 with its text, another `ValueError` 400 with its text, a
//! stored send whose status is not `sent` 502 with the message's error (or
//! [`DELIVERY_FAILED`] when it has none), and a send answers 200 with the full message and
//! attachment rows. Another exception, and an outcome the owner could not learn, answer
//! Python's global 500; an owner reporting no manager answers the 503.
//!
//! Named divergence COORD-26923-N3: the body is read up to [`read_limit`] bytes, and a larger
//! one answers the content 413 unparsed. Python reads it whole, so it answers the same for
//! oversized content, but sends content within the cap whose excess lies elsewhere, and
//! answers another defect with its own status.

use std::future::poll_fn;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::routing::post;
use gobby_core::admission::{json_decode_error, json_media_type, json_text};
use gobby_core::domain_error::http::python;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::ConfigEpoch;
use http_body::Body as _;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    AttachmentOutcome, AttachmentSend, AttachmentSendRequest, MANAGER_UNAVAILABLE, SendError,
    attachment_cap,
};
use crate::http::admit;

/// The route's path.
pub const ATTACHMENT_PATH: &str = "/api/comms/attachment";

/// Python's 400 detail for a filename that is not a bare `.txt` or `.log` name.
pub const BAD_FILENAME: &str = "filename must be a bare .txt or .log name";

/// Python's 502 detail for a failed send whose message records no error.
pub const DELIVERY_FAILED: &str = "Attachment delivery failed";

/// The prefix of the private temp dir the content is written under.
pub const TEMP_DIR_PREFIX: &str = "gobby-comms-";

/// The most body bytes one byte of content takes: JSON may write it as `\u0001`.
const ESCAPED_BYTE: u64 = 6;

/// The body bytes allowed beyond the content: the other fields, the caption among them, and
/// whitespace.
const ENVELOPE_ALLOWANCE: u64 = 1024 * 1024;

/// The most body bytes read under a content cap of `cap`, so content within the cap fits
/// however UTF-8 JSON escapes it. A heavily escaped UTF-16 or UTF-32 body can pass the limit
/// although its content is within the cap.
fn read_limit(cap: u64) -> u64 {
    cap.saturating_mul(ESCAPED_BYTE)
        .saturating_add(ENVELOPE_ALLOWANCE)
}

/// FastAPI's 400 detail for a body that could not be read.
pub(crate) const UNREADABLE_BODY: &str = "There was an error parsing the body";

/// Why a body was not read whole.
pub(crate) enum ReadFailure {
    OverLimit,
    Broken,
}

/// The whole of `body`, unless it passes `limit` bytes or its read fails.
pub(crate) async fn read_limited(mut body: Body, limit: u64) -> Result<Vec<u8>, ReadFailure> {
    let mut bytes = Vec::new();
    while let Some(frame) = poll_fn(|context| Pin::new(&mut body).poll_frame(context)).await {
        let Ok(data) = frame.map_err(|_| ReadFailure::Broken)?.into_data() else {
            continue;
        };
        let size = u64::try_from(bytes.len().saturating_add(data.len())).unwrap_or(u64::MAX);
        if size > limit {
            return Err(ReadFailure::OverLimit);
        }
        bytes.extend_from_slice(&data);
    }
    Ok(bytes)
}

/// Python's `_ATTACHMENT_FILENAME`, anchored for `fullmatch`.
static BARE_FILENAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_-][A-Za-z0-9._-]{0,59}\.(txt|log)\z").ok());

/// The route's services: the send owner, when one is bound, and the configuration epochs the
/// cap is read from.
#[derive(Clone)]
pub struct AttachmentRoute {
    send: Option<Arc<dyn AttachmentSend>>,
    config: watch::Receiver<ConfigEpoch>,
}

impl AttachmentRoute {
    pub fn new(
        send: Option<Arc<dyn AttachmentSend>>,
        config: watch::Receiver<ConfigEpoch>,
    ) -> Self {
        Self { send, config }
    }
}

/// The route, for a door that mounts it. Nothing mounts it yet.
pub fn attachment_router<S: Clone + Send + Sync + 'static>(route: AttachmentRoute) -> Router<S> {
    Router::new().route(
        ATTACHMENT_PATH,
        post(move |request: Request| {
            let route = route.clone();
            async move { send_attachment(&route, request).await }
        }),
    )
}

/// Python's `_ATTACHMENT_FILENAME.fullmatch(name)`:
/// `[A-Za-z0-9_-][A-Za-z0-9._-]{0,59}\.(txt|log)`.
pub fn bare_filename(name: &str) -> bool {
    BARE_FILENAME
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(name))
}

/// Python's `SendAttachmentRequest`.
struct AttachmentBody {
    channel_name: String,
    filename: String,
    content: String,
    caption: String,
}

async fn send_attachment(route: &AttachmentRoute, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let json = parts
        .headers
        .get(CONTENT_TYPE)
        .is_none_or(|header| json_media_type(header.as_bytes()));
    // One reading of the cap serves the read limit and the content check.
    let Some(cap) = attachment_cap(&route.config.borrow()) else {
        return internal("communications.attachment_cap");
    };
    let bytes = match read_limited(body, read_limit(cap)).await {
        Ok(bytes) => bytes,
        Err(ReadFailure::OverLimit) => return over_cap(cap),
        Err(ReadFailure::Broken) => {
            return detail(StatusCode::BAD_REQUEST, UNREADABLE_BODY);
        }
    };
    let body = match read_body(&bytes, json) {
        Ok(body) => body,
        Err((status, refusal)) => return json_response(status, &refusal),
    };
    let Some(send) = route.send.as_ref() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, MANAGER_UNAVAILABLE);
    };
    if !bare_filename(&body.filename) {
        return detail(StatusCode::BAD_REQUEST, BAD_FILENAME);
    }
    let size = u64::try_from(body.content.len()).unwrap_or(u64::MAX);
    if size > cap {
        return over_cap(cap);
    }

    // Removed when dropped: after the answer, on an error, or if the request is cancelled.
    let Ok(dir) = PrivateDir::create() else {
        return internal("communications.attachment_temp_dir");
    };
    let Ok(file) = dir.write(&body.filename, body.content.as_bytes()) else {
        return internal("communications.attachment_temp_file");
    };
    let request = AttachmentSendRequest {
        channel_name: body.channel_name,
        file,
        filename: Some(body.filename),
        content_type: "text/plain".to_owned(),
        caption: body.caption,
        session_id: None,
        metadata: None,
    };
    let outcome = send.send_attachment(&request).await;
    drop(dir);
    answer(outcome)
}

/// The route's answer to a send the owner answered.
fn answer(outcome: Result<AttachmentOutcome, SendError>) -> Response<Body> {
    match outcome {
        Ok(AttachmentOutcome::Sent {
            message,
            attachment,
        }) => json_response(
            StatusCode::OK,
            &json!({"message": message, "attachment": attachment}),
        ),
        Ok(AttachmentOutcome::Failed { error, .. }) => detail(
            StatusCode::BAD_GATEWAY,
            error
                .as_deref()
                .filter(|error| !error.is_empty())
                .unwrap_or(DELIVERY_FAILED),
        ),
        Ok(AttachmentOutcome::NotFound(error)) => detail(StatusCode::NOT_FOUND, &error),
        Ok(AttachmentOutcome::Invalid { error, .. }) => detail(StatusCode::BAD_REQUEST, &error),
        Err(SendError::Unavailable) => detail(StatusCode::SERVICE_UNAVAILABLE, MANAGER_UNAVAILABLE),
        // Python's global handler: the exception's text is never rendered.
        Err(SendError::Raised(_)) => internal("communications.send_attachment"),
        Err(SendError::Unknown) => internal("communications.send_attachment_outcome"),
    }
}

/// The body as FastAPI reads and validates `SendAttachmentRequest`, or its answer: 400 for
/// bytes that are not text, else 422 with the `detail` list.
fn read_body(bytes: &[u8], json: bool) -> Result<AttachmentBody, (StatusCode, Value)> {
    let invalid =
        |errors: Vec<Value>| (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": errors}));
    let missing_body = || {
        invalid(vec![json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
        })])
    };
    if bytes.is_empty() {
        return Err(missing_body());
    }
    let value = if json {
        let Some(text) = json_text(bytes) else {
            return Err((StatusCode::BAD_REQUEST, json!({"detail": UNREADABLE_BODY})));
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => value,
            Err(refused) => {
                let (at, error) = json_decode_error(&text).map_or_else(
                    || (0, refused.to_string()),
                    |(at, error)| (at, error.to_owned()),
                );
                return Err(invalid(vec![json!({
                    "type": "json_invalid", "loc": ["body", at], "msg": "JSON decode error",
                    "input": {}, "ctx": {"error": error},
                })]));
            }
        }
    } else {
        Value::String(String::from_utf8_lossy(bytes).into_owned())
    };
    let object = match value {
        Value::Null => return Err(missing_body()),
        Value::Object(object) => object,
        other => {
            return Err(invalid(vec![json!({
                "type": "model_attributes_type", "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": other,
            })]));
        }
    };
    let mut errors = Vec::new();
    let mut field = |name: &str, default: Option<&str>| -> String {
        match (object.get(name), default) {
            (Some(Value::String(text)), _) => text.clone(),
            (None, Some(default)) => default.to_owned(),
            (None, None) => {
                errors.push(json!({
                    "type": "missing", "loc": ["body", name], "msg": "Field required",
                    "input": Value::Object(object.clone()),
                }));
                String::new()
            }
            (Some(other), _) => {
                errors.push(json!({
                    "type": "string_type", "loc": ["body", name],
                    "msg": "Input should be a valid string", "input": other,
                }));
                String::new()
            }
        }
    };
    let body = AttachmentBody {
        channel_name: field("channel_name", None),
        filename: field("filename", None),
        content: field("content", None),
        caption: field("caption", Some("")),
    };
    if errors.is_empty() {
        Ok(body)
    } else {
        Err(invalid(errors))
    }
}

/// A private temp dir, `0700`, named `gobby-comms-<random>`, removed with everything in it
/// when dropped.
struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    fn create() -> std::io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("{TEMP_DIR_PREFIX}{}", Uuid::new_v4().simple()));
        let mut builder = std::fs::DirBuilder::new();
        // Owner-only whatever the umask; creating never follows or reuses an existing entry.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self { path })
    }

    /// Writes `content` to a new owner-only file `name` in the dir.
    fn write(&self, name: &str, content: &[u8]) -> std::io::Result<PathBuf> {
        let path = self.path.join(Path::new(name));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        file.write_all(content)?;
        Ok(path)
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        // A failure is not logged: the error would name the temp root.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn internal(operation: &'static str) -> Response<Body> {
    let (status, body) =
        python::internal_500(&DomainError::new(DomainErrorClass::Internal, operation));
    json_response(status, &body)
}

/// Python's 413 for content over the cap.
fn over_cap(cap: u64) -> Response<Body> {
    detail(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("content exceeds {cap} bytes"),
    )
}

pub(crate) fn detail(status: StatusCode, detail: &str) -> Response<Body> {
    json_response(status, &json!({"detail": detail}))
}

pub(crate) fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
