//! Remote attachment requests through the node front door to a loopback hub.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::{StreamExt, stream};
use gobby_core::api_key_format;
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::lifecycle::pid_file::PidFileClaim;
use gobby_daemon::state::NodeServices;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::common::{TIMEOUT, channel};

const UPLOAD: &str = "/api/chat/attachments";
const ITEM: &str = "/api/chat/attachments/55978702-1661-4bee-bc5f-37e2afda7220";
const CONTENT: &str = "/api/chat/attachments/55978702-1661-4bee-bc5f-37e2afda7220/content";
const HOP: &str = "x-gobby-files-proxy-hop";
const MULTIPART: &str = "multipart/form-data; boundary=attachment";
const FIRST: &str =
    "--attachment\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\r\n";
const LAST: &str = "hello\r\n--attachment--\r\n";

#[tokio::test]
async fn dormant_attachment_routes_use_the_unmodified_node_relay() {
    let hub = Router::new().fallback(|request: Request<Body>| async move {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        let hop = parts.headers.get(HOP).map(|value| value.to_str().unwrap());
        (
            [(header::CONTENT_TYPE, "application/json")],
            json!([
                parts.method.as_str(),
                parts.uri.path(),
                hop,
                std::str::from_utf8(&body).unwrap(),
            ])
            .to_string(),
        )
    });
    let fixture = RelayFixture::start(hub, "proxy").await;
    for (method, path) in [
        (Method::POST, UPLOAD),
        (Method::GET, CONTENT),
        (Method::DELETE, ITEM),
    ] {
        for hop in [None, Some("previous-hop")] {
            let mut request = Request::builder().method(method.clone()).uri(path);
            if let Some(hop) = hop {
                request = request.header(HOP, hop);
            }
            let body = if method == Method::POST {
                "original upload bytes"
            } else {
                ""
            };
            let response = fixture.send(request.body(Body::from(body)).unwrap()).await;
            assert_eq!(
                json_answer(response).await,
                (StatusCode::OK, json!([method.as_str(), path, hop, body])),
                "dormant {method} {path}, incoming hop {hop:?}",
            );
        }
    }
}

struct RelayFixture {
    door: FrontDoor,
    hub: JoinHandle<()>,
    _claim: PidFileClaim,
    _home: tempfile::TempDir,
}

impl RelayFixture {
    async fn start(hub: Router, projects_backend: &str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let home = tempfile::tempdir().unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let path = channel::write_bootstrap(home.path(), &origin, None, None);
        let mut contents = std::fs::read_to_string(&path).unwrap();
        contents.push_str(&format!(
            "front_door:\n  routes:\n    projects: {projects_backend}\n"
        ));
        std::fs::write(&path, &contents).unwrap();
        let bootstrap = parse_hub_database_bootstrap(&contents).unwrap().unwrap();
        let (node, claim) = NodeServices::prepare(&bootstrap, &path, home.path())
            .unwrap()
            .unwrap();
        Self {
            door: FrontDoor::node(node, false),
            hub: tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() }),
            _claim: claim,
            _home: home,
        }
    }

    async fn send(&self, request: Request<Body>) -> Response<Body> {
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        tokio::time::timeout(TIMEOUT, self.door.handle(request, peer, false))
            .await
            .expect("attachment relay response")
    }
}

impl Drop for RelayFixture {
    fn drop(&mut self) {
        self.hub.abort();
    }
}

async fn body_bytes(response: Response<Body>) -> Bytes {
    tokio::time::timeout(TIMEOUT, to_bytes(response.into_body(), 16 * 1024))
        .await
        .expect("attachment relay body deadline")
        .unwrap()
}

async fn json_answer(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    (
        status,
        serde_json::from_slice(&body_bytes(response).await).unwrap(),
    )
}

fn object_required() -> (StatusCode, Value) {
    (
        StatusCode::BAD_GATEWAY,
        json!({"detail": "hub returned a non-object JSON body"}),
    )
}

async fn assert_hop_refused(fixture: &RelayFixture, method: Method, path: &str) {
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = Arc::clone(&polls);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(HOP, "1")
        .body(Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(b"unread"))
        })))
        .unwrap();
    let response = fixture.send(request).await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "repeated files hop"
    );
    assert_eq!(
        json_answer(response).await,
        (
            StatusCode::CONFLICT,
            json!({"detail": {"error": "hop_refused", "message": "repeated files proxy hop"}}),
        )
    );
    assert_eq!(polls.load(Ordering::Relaxed), 0);
}

struct CallerKey(String);

impl KeyResolver for CallerKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "attachment-caller".into(),
                machine_id: "attachment-machine".into(),
                key_id: "attachment-key".into(),
            }))
        })
    }
}

#[tokio::test]
async fn remote_upload_preserves_stream_and_requires_object() {
    let key = api_key_format::generate();
    let bearer = format!("Bearer {key}");
    let rejected = format!("Bearer {}", api_key_format::generate());
    let auth = Arc::new(
        AuthState::new(
            "test-attachment-hub".into(),
            Some(Arc::new(CallerKey(api_key_format::hash(&key)))),
            Default::default(),
        )
        .unwrap(),
    );
    let hub_read = Arc::new(Notify::new());
    let first_chunk = Arc::clone(&hub_read);
    let (seen, mut observed) = mpsc::unbounded_channel();
    let hub = Router::new().fallback(move |mut request: Request<Body>| {
        let auth = Arc::clone(&auth);
        let first_chunk = Arc::clone(&first_chunk);
        let seen = seen.clone();
        async move {
            assert_eq!(request.method(), Method::POST);
            assert_eq!(request.uri().path(), UPLOAD);
            seen.send(request.headers().clone()).unwrap();
            if let Err(response) = auth.authenticate(&mut request).await {
                return *response;
            }
            let result = if request.uri().query() == Some("shape=array") {
                "[]"
            } else {
                let mut stream = request.into_body().into_data_stream();
                let first = stream.next().await.unwrap().unwrap();
                assert!(!first.is_empty());
                assert!(FIRST.as_bytes().starts_with(&first));
                first_chunk.notify_one();
                let mut wire = first.to_vec();
                while let Some(part) = stream.next().await {
                    wire.extend_from_slice(&part.unwrap());
                }
                assert_eq!(wire, [FIRST.as_bytes(), LAST.as_bytes()].concat());
                r#"{"id":"from-owner"}"#
            };
            Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(result))
                .unwrap()
        }
    });
    let fixture = RelayFixture::start(hub, "native").await;
    let chunks = stream::iter([Ok::<_, Infallible>(Bytes::from_static(FIRST.as_bytes()))]).chain(
        stream::once(async move {
            hub_read.notified().await;
            Ok(Bytes::from_static(LAST.as_bytes()))
        }),
    );
    let request = Request::post(UPLOAD)
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, MULTIPART)
        .header(header::CONNECTION, "x-fixture-connection")
        .header("x-fixture-connection", "discard me")
        .body(Body::from_stream(chunks))
        .unwrap();
    assert_eq!(
        json_answer(fixture.send(request).await).await,
        (StatusCode::OK, json!({"id": "from-owner"}))
    );
    let accepted_headers = observed.try_recv().unwrap();
    assert!(accepted_headers[header::AUTHORIZATION] == bearer.as_str());
    assert_eq!(accepted_headers[header::CONTENT_TYPE], MULTIPART);
    assert!(!accepted_headers.contains_key("x-fixture-connection"));

    let request = Request::post(UPLOAD)
        .header(header::AUTHORIZATION, &rejected)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        fixture.send(request).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(observed.try_recv().unwrap()[header::AUTHORIZATION] == rejected.as_str());

    let request = Request::post(format!("{UPLOAD}?shape=array"))
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json_answer(fixture.send(request).await).await,
        object_required()
    );
    assert_eq!(
        accepted_headers
            .get(HOP)
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(observed.try_recv().unwrap()[HOP], "1");
}

#[tokio::test]
async fn remote_content_preserves_status_range_and_hop_refusal() {
    let (seen, mut observed) = mpsc::unbounded_channel();
    let hub = Router::new().fallback(move |request: Request<Body>| {
        let seen = seen.clone();
        async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(request.uri().path(), CONTENT);
            seen.send(request.headers().clone()).unwrap();
            let response = Response::builder().header(header::ETAG, "\"fixture\"");
            if request.headers().contains_key(header::IF_NONE_MATCH) {
                response
                    .status(StatusCode::NOT_MODIFIED)
                    .body(Body::empty())
                    .unwrap()
            } else if request.headers().contains_key(header::RANGE) {
                response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, "bytes 1-2/5")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("el"))
                    .unwrap()
            } else {
                response
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(
                        header::CONTENT_DISPOSITION,
                        "inline; filename=\"fixture.txt\"",
                    )
                    .body(Body::from("hello"))
                    .unwrap()
            }
        }
    });
    let fixture = RelayFixture::start(hub, "native").await;
    let full = fixture
        .send(Request::get(CONTENT).body(Body::empty()).unwrap())
        .await;
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(
        full.headers()[header::CONTENT_DISPOSITION],
        "inline; filename=\"fixture.txt\""
    );
    assert_eq!(body_bytes(full).await, "hello");

    let request = Request::get(CONTENT)
        .header(header::RANGE, "bytes=1-2")
        .body(Body::empty())
        .unwrap();
    let partial = fixture.send(request).await;
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes 1-2/5");
    assert_eq!(partial.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(body_bytes(partial).await, "el");

    let request = Request::get(CONTENT)
        .header(header::IF_NONE_MATCH, "\"fixture\"")
        .body(Body::empty())
        .unwrap();
    let unchanged = fixture.send(request).await;
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(unchanged.headers()[header::ETAG], "\"fixture\"");
    assert!(body_bytes(unchanged).await.is_empty());

    let full_headers = observed.try_recv().unwrap();
    let partial_headers = observed.try_recv().unwrap();
    let unchanged_headers = observed.try_recv().unwrap();
    assert_eq!(partial_headers[header::RANGE], "bytes=1-2");
    assert_eq!(unchanged_headers[header::IF_NONE_MATCH], "\"fixture\"");
    assert_hop_refused(&fixture, Method::GET, CONTENT).await;
    assert!(
        observed.try_recv().is_err(),
        "no repeated request at the owner"
    );
    for headers in [full_headers, partial_headers, unchanged_headers] {
        assert_eq!(headers[HOP], "1");
    }
}

#[tokio::test]
async fn remote_delete_relays_with_object_and_hop_checks() {
    let (seen, mut observed) = mpsc::unbounded_channel();
    let hub = Router::new().fallback(move |request: Request<Body>| {
        let seen = seen.clone();
        async move {
            assert_eq!(request.method(), Method::DELETE);
            assert_eq!(request.uri().path(), ITEM);
            seen.send(request.headers().clone()).unwrap();
            let body = if request.uri().query() == Some("shape=array") {
                "[]"
            } else {
                r#"{"ok":true}"#
            };
            ([(header::CONTENT_TYPE, "application/json")], body)
        }
    });
    let fixture = RelayFixture::start(hub, "native").await;
    let request = Request::delete(ITEM).body(Body::empty()).unwrap();
    assert_eq!(
        json_answer(fixture.send(request).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );

    let request = Request::delete(format!("{ITEM}?shape=array"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        json_answer(fixture.send(request).await).await,
        object_required()
    );

    let first = observed.try_recv().unwrap();
    let second = observed.try_recv().unwrap();
    assert_hop_refused(&fixture, Method::DELETE, ITEM).await;
    assert!(
        observed.try_recv().is_err(),
        "no repeated request at the owner"
    );
    assert_eq!(first[HOP], "1");
    assert_eq!(second[HOP], "1");
}
