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
            let (status, answered) = answer(&owner, route, &[("accept-encoding", "gzip")]).await;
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
