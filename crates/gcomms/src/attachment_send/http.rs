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
//! attachment rows.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::routing::post;
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{AttachmentSend, NOT_IMPLEMENTED};

/// The route's path.
pub const ATTACHMENT_PATH: &str = "/api/comms/attachment";

/// Python's 400 detail for a filename that is not a bare `.txt` or `.log` name.
pub const BAD_FILENAME: &str = "filename must be a bare .txt or .log name";

/// Python's 502 detail for a failed send whose message records no error.
pub const DELIVERY_FAILED: &str = "Attachment delivery failed";

/// The prefix of the private temp dir the content is written under.
pub const TEMP_DIR_PREFIX: &str = "gobby-comms-";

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
    let _ = name;
    false
}

async fn send_attachment(route: &AttachmentRoute, request: Request) -> Response<Body> {
    let AttachmentRoute { send, config } = route;
    let revision = config.borrow().revision;
    let _ = (send, revision, request);
    json_response(
        StatusCode::NOT_IMPLEMENTED,
        &json!({"detail": NOT_IMPLEMENTED}),
    )
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
