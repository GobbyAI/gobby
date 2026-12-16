//! Confined admission refusals on the canonical hub USER.md and attachment routes.
//!
//! Each test first pins the family scope decision the front door applies before
//! dispatch, then proves the refused request changed nothing on disk or in the hub.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::stream;
use gobby_core::admission::{ObjectScope, Refusal};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::json;
use uuid::Uuid;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

const USER: &str = "/api/hub/user";
const ATTACHMENTS: &str = "/api/hub/chat/attachments";
const FOREIGN_PROJECT: &str = "5d0c7a1e-3b64-4f0e-9a2c-8e1f47b6d903";
const PROFILE: &str = "USER.md";
const SAVED_PROFILE: &[u8] = b"# Saved profile\n";
const NAME: &str = "pixel.png";
const BYTES: &[u8; 16] = b"\x89PNG\r\n\x1a\nfixture!";
const BOUNDARY: &str = "admission-refusal-boundary";
const REDUNDANT_PATH: &str = "fixture/stored-path-is-not-the-locator.png";

/// The isolated hub is required: a missing hub fails the proof instead of skipping it.
async fn hub() -> (RunDatabase, Arc<Pool>) {
    database()
        .await
        .expect("admission refusal proofs require the isolated test hub")
}

/// A request body that counts every poll, so a refusal can prove it was never read.
fn counted_body(bytes: Vec<u8>) -> (Body, Arc<AtomicUsize>) {
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = Arc::clone(&polls);
    let body = Body::from_stream(stream::once(async move {
        body_polls.fetch_add(1, Ordering::Relaxed);
        Ok::<_, Infallible>(Bytes::from(bytes))
    }));
    (body, polls)
}

fn scope_of(routes: &dyn RouteFamily<()>, request: &Request<Body>) -> Option<ObjectScope> {
    routes
        .browser_scope()
        .expect("Projects must declare a browser scope")
        .object_scope(request.method(), request.uri().path())
}

/// The response the front door answers for a `Refuse` scope.
async fn front_door_refusal() -> (StatusCode, serde_json::Value) {
    json_response(
        Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response(),
    )
    .await
}

fn forbidden() -> (StatusCode, serde_json::Value) {
    (
        StatusCode::FORBIDDEN,
        json!({"code": "browser_route_forbidden", "error": "Request rejected"}),
    )
}

async fn serve(routes: &dyn RouteFamily<()>, request: Request<Body>) -> Response<Body> {
    tokio::time::timeout(
        Duration::from_secs(10),
        routes.serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 0)), request),
    )
    .await
    .expect("attachment route must respond")
    .expect_err("Projects must answer the canonical attachment route")
}

fn stored_files(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(stored_files(&entry.path()));
        } else {
            files.push(entry.path());
        }
    }
    files.sort();
    files
}

async fn attachment_count(pool: &Pool) -> i64 {
    pool.get()
        .await
        .unwrap()
        .query_one("SELECT count(*) FROM chat_attachments", &[])
        .await
        .unwrap()
        .get(0)
}

async fn foreign_project(pool: &Pool) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Foreign admission project')",
            &[&Uuid::parse_str(FOREIGN_PROJECT).unwrap()],
        )
        .await
        .unwrap();
}

/// An unbound queued attachment seeded at its stored locator.
struct Attachment {
    id: Uuid,
    path: PathBuf,
}

impl Attachment {
    async fn seed(fixture: &Fixture, pool: &Pool, project: &str) -> Self {
        let id = Uuid::new_v4();
        let text_id = id.to_string();
        let directory = fixture.files.join(format!(
            "_personal/attachments/{project}/{}/{id}",
            &text_id[..2]
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let path = directory.join(NAME);
        fs::write(&path, BYTES).unwrap();
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO chat_attachments
               (id, machine_id, project_id, filename, mime_type, size_bytes, local_path, published)
             VALUES ($1, $2, $3, $4, 'image/png', 16, $5, TRUE)",
                &[
                    &id,
                    &Uuid::parse_str(MACHINE).unwrap(),
                    &Uuid::parse_str(project).unwrap(),
                    &NAME,
                    &REDUNDANT_PATH,
                ],
            )
            .await
            .unwrap();
        Self { id, path }
    }

    /// The whole stored row, so any column change shows.
    async fn row(&self, pool: &Pool) -> Option<String> {
        pool.get()
            .await
            .unwrap()
            .query_opt(
                "SELECT to_jsonb(a)::text FROM chat_attachments a WHERE id = $1",
                &[&self.id],
            )
            .await
            .unwrap()
            .map(|row| row.get(0))
    }

    async fn claim(&self, pool: &Pool) -> Option<Option<Uuid>> {
        pool.get()
            .await
            .unwrap()
            .query_opt(
                "SELECT claim_token FROM chat_attachments WHERE id = $1",
                &[&self.id],
            )
            .await
            .unwrap()
            .map(|row| row.get(0))
    }
}

#[tokio::test]
async fn confined_hub_user_put_refuses_before_body() {
    let fixture = Fixture::new();
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, SAVED_PROFILE).unwrap();
    let family = fixture.start(None, configured_limits(), None).await;
    let routes: &dyn RouteFamily<()> = &family;
    let (body, polls) = counted_body(br#"{"content":"replacement"}"#.to_vec());
    let mut request = request(Method::PUT, USER, body, confined_caller());
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());

    assert_eq!(scope_of(routes, &request), Some(ObjectScope::Refuse));
    drop(request);
    assert_eq!(front_door_refusal().await, forbidden());
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read(&profile).unwrap(), SAVED_PROFILE);
}

#[tokio::test]
async fn confined_hub_attachment_upload_refuses_before_body() {
    let (_database, pool) = hub().await;
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let mut multipart = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{NAME}\"\r\nContent-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    multipart.extend_from_slice(BYTES);
    multipart.extend_from_slice(
        format!(
            "\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n\
             {PROJECT}\r\n--{BOUNDARY}--\r\n"
        )
        .as_bytes(),
    );
    let (body, polls) = counted_body(multipart);
    let mut request = request(Method::POST, ATTACHMENTS, body, confined_caller());
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        format!("multipart/form-data; boundary={BOUNDARY}")
            .parse()
            .unwrap(),
    );

    assert_eq!(scope_of(routes, &request), Some(ObjectScope::Refuse));
    drop(request);
    assert_eq!(front_door_refusal().await, forbidden());
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert!(stored_files(&fixture.files).is_empty());
    assert_eq!(attachment_count(&pool).await, 0);
}

#[tokio::test]
async fn confined_hub_attachment_delete_refuses_before_mutation() {
    let (_database, pool) = hub().await;
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let row = attachment.row(&pool).await;
    assert!(row.is_some());
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let request = request(
        Method::DELETE,
        &format!("{ATTACHMENTS}/{}", attachment.id),
        Body::empty(),
        confined_caller(),
    );

    assert_eq!(scope_of(routes, &request), Some(ObjectScope::Refuse));
    drop(request);
    assert_eq!(front_door_refusal().await, forbidden());
    assert_eq!(attachment.row(&pool).await, row);
    assert_eq!(attachment.claim(&pool).await, Some(None));
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
}

#[tokio::test]
async fn confined_hub_foreign_attachment_content_is_not_found() {
    let (_database, pool) = hub().await;
    foreign_project(&pool).await;
    let fixture = Fixture::new();
    let own = Attachment::seed(&fixture, &pool, PROJECT).await;
    let foreign = Attachment::seed(&fixture, &pool, FOREIGN_PROJECT).await;
    let row = foreign.row(&pool).await;
    assert!(row.is_some());
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let own_request = request(
        Method::GET,
        &format!("{ATTACHMENTS}/{}/content", own.id),
        Body::empty(),
        confined_caller(),
    );

    assert_eq!(
        scope_of(routes, &own_request),
        Some(ObjectScope::Object { kind: "attachment" })
    );
    let own_response = serve(routes, own_request).await;
    assert_eq!(own_response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(own_response.into_body(), 4096).await.unwrap(),
        &BYTES[..]
    );

    // Opening the persisted foreign locator would yield a different 404.
    fs::remove_file(&foreign.path).unwrap();
    let request = request(
        Method::GET,
        &format!("{ATTACHMENTS}/{}/content?project_id={PROJECT}", foreign.id),
        Body::empty(),
        confined_caller(),
    );
    assert_eq!(
        json_response(serve(routes, request).await).await,
        (StatusCode::NOT_FOUND, json!({"detail": "Not Found"}))
    );
    assert_eq!(foreign.row(&pool).await, row);
    assert_eq!(foreign.claim(&pool).await, Some(None));
    assert!(!foreign.path.exists());
}
