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
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Answers every request alike and keeps the headers it was sent.
    struct Owner {
        status: StatusCode,
        content_type: &'static str,
        body: &'static str,
        seen: Mutex<Vec<HeaderMap>>,
        history_seen: Mutex<Vec<Request<Body>>>,
    }

    impl Owner {
        fn answering(status: StatusCode, content_type: &'static str, body: &'static str) -> Self {
            Self {
                status,
                content_type,
                body,
                seen: Mutex::default(),
                history_seen: Mutex::default(),
            }
        }
    }

    impl FilesOwner for Owner {
        fn forward(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
            self.seen.lock().unwrap().push(request.headers().clone());
            Box::pin(async move {
                Response::builder()
                    .status(self.status)
                    .header(CONTENT_TYPE, self.content_type)
                    .body(Body::from(self.body))
                    .unwrap()
            })
        }

        fn forward_history_delete(
            &self,
            request: PreparedHistoryDelete,
        ) -> BoxFut<'_, Result<Response<Body>, HistoryDeleteError>> {
            self.history_seen
                .lock()
                .unwrap()
                .push(request.into_request());
            Box::pin(async move {
                Ok(Response::builder()
                    .status(self.status)
                    .body(Body::from(self.body))
                    .unwrap())
            })
        }
    }

    #[tokio::test]
    async fn history_delete_dispatches_a_narrow_request_and_returns_the_owner_response() {
        let owner = Owner::answering(StatusCode::UNAUTHORIZED, "application/json", "{}");
        let target = "/api/chat/conversation/messages?session_id=example";
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (
                axum::http::header::RANGE,
                HeaderValue::from_static("bytes=0-9"),
            ),
            (
                axum::http::header::IF_NONE_MATCH,
                HeaderValue::from_static("\"etag\""),
            ),
            (
                axum::http::header::IF_MODIFIED_SINCE,
                HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
            ),
            (
                axum::http::header::AUTHORIZATION,
                HeaderValue::from_static("Bearer fixture-inbound"),
            ),
            (
                axum::http::header::COOKIE,
                HeaderValue::from_static("fixture=1"),
            ),
        ] {
            headers.insert(name, value);
        }

        let response = forward_history_delete(&owner, target.parse().unwrap(), &headers)
            .await
            .expect("the dedicated transport returns the owner's refusal");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(owner.seen.lock().unwrap().is_empty());
        let mut recorded = std::mem::take(&mut *owner.history_seen.lock().unwrap());
        assert_eq!(recorded.len(), 1);
        let request = recorded.pop().unwrap();
        assert_eq!(request.method(), Method::DELETE);
        assert_eq!(request.uri().path_and_query().unwrap().as_str(), target);
        let mut expected = headers;
        expected.remove(axum::http::header::AUTHORIZATION);
        expected.remove(axum::http::header::COOKIE);
        expected.insert(HOP_HEADER, HeaderValue::from_static("1"));
        assert_eq!(request.headers(), &expected);
        assert!(to_bytes(request.into_body(), 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn history_delete_refuses_a_marked_hop_before_transport() {
        let owner = Owner::answering(StatusCode::OK, "application/json", "{}");
        let mut headers = HeaderMap::new();
        headers.insert(HOP_HEADER, HeaderValue::from_static("1"));

        let response = forward_history_delete(
            &owner,
            "/api/chat/conversation/messages".parse().unwrap(),
            &headers,
        )
        .await;

        assert!(matches!(response, Err(HistoryDeleteError::RepeatedHop)));
        assert!(owner.seen.lock().unwrap().is_empty());
        assert!(owner.history_seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn history_delete_refuses_a_target_outside_the_history_route() {
        let owner = Owner::answering(StatusCode::OK, "application/json", "{}");
        let response =
            forward_history_delete(&owner, "/api/health".parse().unwrap(), &HeaderMap::new()).await;

        assert!(matches!(response, Err(HistoryDeleteError::InvalidTarget)));
        assert!(owner.seen.lock().unwrap().is_empty());
        assert!(owner.history_seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn history_delete_refuses_a_noncanonical_conversation_segment() {
        let owner = Owner::answering(StatusCode::OK, "application/json", "{}");
        for segment in [
            "",
            ".",
            "..",
            "%2e",
            "%2E.",
            "left/right",
            "left%2fright",
            "left%5Cright",
        ] {
            let target = format!("/api/chat/{segment}/messages").parse().unwrap();
            let result = forward_history_delete(&owner, target, &HeaderMap::new()).await;

            assert!(
                matches!(result, Err(HistoryDeleteError::InvalidTarget)),
                "segment {segment:?}"
            );
            assert!(owner.history_seen.lock().unwrap().is_empty());
        }
    }

    async fn answer(
        owner: &Owner,
        route: AttachmentRoute,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut request = Request::builder();
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = relay(owner, route, request.body(Body::empty()).unwrap()).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    const OBJECT_REQUIRED: &str = r#"{"detail":"hub returned a non-object JSON body"}"#;

    #[test]
    fn only_the_three_owner_routes_are_relayed() {
        const ROOT: &str = "/api/chat/attachments";
        let cases = [
            (Method::POST, "", Some(AttachmentRoute::Upload)),
            (Method::GET, "/a/content", Some(AttachmentRoute::Content)),
            (Method::DELETE, "/a", Some(AttachmentRoute::Delete)),
            (Method::GET, "", None),
            (Method::GET, "/limits", None),
            (Method::GET, "//content", None),
            (Method::DELETE, "/", None),
            (Method::DELETE, "/a/b", None),
            (Method::POST, "-other", None),
        ];
        for (method, rest, route) in cases {
            let path = format!("{ROOT}{rest}");
            assert_eq!(
                AttachmentRoute::of(&method, &path),
                route,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn every_route_refuses_a_repeated_hop() {
        for route in [
            AttachmentRoute::Upload,
            AttachmentRoute::Content,
            AttachmentRoute::Delete,
        ] {
            let owner = Owner::answering(StatusCode::OK, "application/json", "{}");
            let (status, _) = answer(&owner, route, &[(HOP_HEADER, " "), (HOP_HEADER, "1")]).await;
            assert_eq!(status, StatusCode::CONFLICT, "{route:?}");
            assert!(owner.seen.lock().unwrap().is_empty(), "{route:?}");

            let (status, _) = answer(&owner, route, &[(HOP_HEADER, " ")]).await;
            assert_eq!(status, StatusCode::OK, "{route:?} with a blank marker");
            assert_eq!(owner.seen.lock().unwrap()[0][HOP_HEADER], "1");
        }
    }

    #[tokio::test]
    async fn a_connection_header_cannot_remove_the_marker() {
        let owner = Owner::answering(StatusCode::OK, "application/json", "{}");
        let headers = [(
            "connection",
            "x-caller, X-Gobby-Files-Proxy-Hop, keep-alive",
        )];
        answer(&owner, AttachmentRoute::Upload, &headers).await;
        let seen = owner.seen.lock().unwrap();
        assert_eq!(seen[0][CONNECTION], "x-caller, keep-alive");
        assert_eq!(seen[0][HOP_HEADER], "1");
    }

    #[tokio::test]
    async fn a_successful_upload_or_delete_must_answer_an_object() {
        let object = r#"{"b": 1, "a": 2}"#;
        for route in [AttachmentRoute::Upload, AttachmentRoute::Delete] {
            for (content_type, body, expected) in [
                (
                    "application/json; charset=utf-8",
                    object,
                    (StatusCode::OK, object),
                ),
                (
                    "application/json",
                    "not json",
                    (StatusCode::BAD_GATEWAY, OBJECT_REQUIRED),
                ),
                (
                    "application/json",
                    "",
                    (StatusCode::BAD_GATEWAY, OBJECT_REQUIRED),
                ),
                (
                    "text/plain",
                    object,
                    (StatusCode::BAD_GATEWAY, OBJECT_REQUIRED),
                ),
            ] {
                let owner = Owner::answering(StatusCode::OK, content_type, body);
                let (status, answered) =
                    answer(&owner, route, &[("accept-encoding", "gzip")]).await;
                assert_eq!((status, answered.as_str()), expected, "{route:?}");
                assert!(!owner.seen.lock().unwrap()[0].contains_key(ACCEPT_ENCODING));
            }
        }
    }

    #[tokio::test]
    async fn the_owners_refusal_passes_through() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::PAYLOAD_TOO_LARGE,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let owner = Owner::answering(status, "text/plain", "refused");
            assert_eq!(
                answer(&owner, AttachmentRoute::Upload, &[]).await,
                (status, "refused".to_owned())
            );
        }
    }
}
