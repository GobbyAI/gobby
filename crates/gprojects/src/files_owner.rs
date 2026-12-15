//! Attachment requests a remote-mode daemon sends to the files owner, its hub.
//!
//! The owner holds the bytes and the rows, so nothing here reads or writes a local file. The
//! caller's own credential travels with the request, and the owner admits or refuses on it.

use axum::body::{Body, to_bytes};
use axum::http::header::{
    ACCEPT_ENCODING, CONNECTION, CONTENT_TYPE, IF_MODIFIED_SINCE, IF_NONE_MATCH, RANGE,
};
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

/// Marks a request one daemon already relayed to the files owner.
pub const HOP_HEADER: &str = "x-gobby-files-proxy-hop";

/// Sends one request to the files owner. Both bodies stream, and the answer keeps the owner's
/// status and headers. An owner that cannot be reached is an error response.
pub trait FilesOwner: Send + Sync {
    fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>>;

    /// Send a prepared history DELETE using the owner's configured credential source.
    fn forward_history_delete(
        &self,
        _request: PreparedHistoryDelete,
    ) -> BoxFut<'_, Result<Response<Body>, HistoryDeleteError>> {
        Box::pin(async { Err(HistoryDeleteError::Unavailable) })
    }
}

/// An admitted owner request with a relative target, empty body and limited headers.
pub struct PreparedHistoryDelete(Request<Body>);

impl PreparedHistoryDelete {
    /// Consume the prepared request in the owner transport.
    pub fn into_request(self) -> Request<Body> {
        self.0
    }
}

/// Failures before an owner response is available to the history handler.
#[derive(Debug, PartialEq, Eq)]
pub enum HistoryDeleteError {
    RepeatedHop,
    /// The conversation path segment is outside the history route contract.
    InvalidTarget,
    Unavailable,
    TimedOut,
    /// The owner response exceeded the history transport's byte limit.
    ResponseTooLarge,
    Transport,
}

/// Forward an admitted, normalized history DELETE to the configured owner.
pub async fn forward_history_delete(
    owner: &dyn FilesOwner,
    target: PathAndQuery,
    headers: &HeaderMap,
) -> Result<Response<Body>, HistoryDeleteError> {
    if was_relayed(headers) {
        return Err(HistoryDeleteError::RepeatedHop);
    }
    let conversation = target
        .path()
        .strip_prefix("/api/chat/")
        .and_then(|path| path.strip_suffix("/messages"));
    if !conversation.is_some_and(is_canonical_conversation_segment) {
        return Err(HistoryDeleteError::InvalidTarget);
    }
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri(Uri::from(target))
        .body(Body::empty())
        .map_err(|_| HistoryDeleteError::Transport)?;
    let forwarded = request.headers_mut();
    for name in [CONTENT_TYPE, RANGE, IF_NONE_MATCH, IF_MODIFIED_SINCE] {
        for value in headers.get_all(&name) {
            forwarded.append(name.clone(), value.clone());
        }
    }
    mark_relayed(forwarded);
    owner
        .forward_history_delete(PreparedHistoryDelete(request))
        .await
}

fn is_canonical_conversation_segment(segment: &str) -> bool {
    let mut bytes = segment.bytes();
    let mut decoded_len = 0;
    let mut all_dots = true;
    while let Some(byte) = bytes.next() {
        let decoded = if byte == b'%' {
            let high = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let low = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return false;
            };
            (high * 16 + low) as u8
        } else {
            byte
        };
        // A decoded percent can introduce a second escape during downstream decoding.
        if matches!(decoded, b'/' | b'\\' | b'%') || decoded.is_ascii_control() {
            return false;
        }
        decoded_len += 1;
        all_dots &= decoded == b'.';
    }
    decoded_len != 0 && (!all_dots || decoded_len > 2)
}

/// An attachment route the files owner answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentRoute {
    Upload,
    Content,
    Delete,
}

impl AttachmentRoute {
    /// The route `method` and the decoded `path` name.
    pub fn of(method: &Method, path: &str) -> Option<Self> {
        let rest: Vec<&str> = path
            .strip_prefix("/api/chat/attachments")?
            .split('/')
            .collect();
        match (method, rest.as_slice()) {
            (&Method::POST, [""]) => Some(Self::Upload),
            (&Method::GET, ["", id, "content"]) if !id.is_empty() => Some(Self::Content),
            (&Method::DELETE, ["", id]) if !id.is_empty() => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Relays one attachment request. A request that was already relayed is refused before its
/// body is read. A successful upload or delete must answer a JSON object.
pub async fn relay(
    owner: &dyn FilesOwner,
    route: AttachmentRoute,
    mut request: Request<Body>,
) -> Response<Body> {
    if was_relayed(request.headers()) {
        return detail(
            StatusCode::CONFLICT,
            json!({"error": "hop_refused", "message": "repeated files proxy hop"}),
        );
    }
    mark_relayed(request.headers_mut());
    if route == AttachmentRoute::Content {
        return owner.forward(request).await;
    }
    // The answer is read here, so it must arrive unencoded.
    request.headers_mut().remove(ACCEPT_ENCODING);
    let response = owner.forward(request).await;
    if response.status().is_success() {
        require_object(response).await
    } else {
        response
    }
}

/// A blank marker does not count.
fn was_relayed(headers: &HeaderMap) -> bool {
    headers
        .get_all(HOP_HEADER)
        .iter()
        .any(|value| !value.as_bytes().trim_ascii().is_empty())
}

/// Sets the marker. A `Connection` token naming it is dropped, or the hop-by-hop strip would
/// delete the marker and the next daemon could relay the request again.
fn mark_relayed(headers: &mut HeaderMap) {
    let kept: Vec<&str> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|token| !token.is_empty() && !token.eq_ignore_ascii_case(HOP_HEADER))
        .collect();
    let kept = HeaderValue::try_from(kept.join(", ")).ok();
    headers.remove(CONNECTION);
    if let Some(kept) = kept.filter(|value| !value.is_empty()) {
        headers.insert(CONNECTION, kept);
    }
    headers.insert(HOP_HEADER, HeaderValue::from_static("1"));
}

/// Passes the owner's answer through unchanged when it is a JSON object.
async fn require_object(response: Response<Body>) -> Response<Body> {
    let (parts, body) = response.into_parts();
    let is_json = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    if is_json {
        match to_bytes(body, usize::MAX).await {
            Ok(bytes) if serde_json::from_slice::<Map<String, Value>>(&bytes).is_ok() => {
                return Response::from_parts(parts, Body::from(bytes));
            }
            Ok(_) => {}
            Err(error) => log::warn!("files owner answer could not be read: {error}"),
        }
    }
    detail(
        StatusCode::BAD_GATEWAY,
        json!("hub returned a non-object JSON body"),
    )
}

fn detail(status: StatusCode, detail: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(json!({ "detail": detail }).to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
#[path = "../tests/unit/files_owner.rs"]
mod tests;
