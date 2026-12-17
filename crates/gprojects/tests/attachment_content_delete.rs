use std::fs::{self, FileTimes};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::StreamExt;
use gobby_core::admission::{AgentClaims, Caller, ObjectScope, Refusal};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_projects::ProjectsNamespace;
use gobby_projects::attachments::cleanup::{
    AttachmentOwner, CleanupOutcome, CleanupScope, remove_owned_attachment,
};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use gobby_projects::files_owner::HOP_HEADER;
use gobby_test_support::database::RunDatabase;
use serde_json::json;
use tokio::net::TcpListener;
use uuid::Uuid;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

const FOREIGN_PROJECT: &str = "ff5af984-a850-4a71-8a5b-caaea862a474";
const NAME: &str = "pixel.png";
const BYTES: &[u8; 16] = b"\x89PNG\r\n\x1a\nfixture!";
const LAST_MODIFIED: &str = "Tue, 14 Nov 2023 22:13:20 GMT";
const ETAG: &str = "\"37a2d2ee0dcb072becf5c82d87399f99\"";
const REDUNDANT_PATH: &str = "fixture/stored-path-is-not-the-locator.png";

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
        fs::File::open(&path)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            )
            .unwrap();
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

    fn content(&self, caller: Caller) -> Request<Body> {
        request(
            Method::GET,
            &format!("/api/chat/attachments/{}/content", self.id),
            Body::empty(),
            caller,
        )
    }

    fn delete(&self, caller: Caller) -> Request<Body> {
        request(
            Method::DELETE,
            &format!("/api/chat/attachments/{}", self.id),
            Body::empty(),
            caller,
        )
    }
}

async fn serve(routes: &dyn RouteFamily<()>, request: Request<Body>) -> Response<Body> {
    let is_claimed = routes
        .route_claims()
        .iter()
        .any(|claim| claim.matches(request.method(), request.uri().path(), false));
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        routes.serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 0)), request),
    )
    .await
    .expect("attachment route must respond")
    .expect_err("Projects must answer the attachment route");
    assert!(
        is_claimed || !response.status().is_success(),
        "Projects must own successful attachment routes"
    );
    response
}

async fn body(response: Response<Body>) -> Vec<u8> {
    to_bytes(response.into_body(), 4096).await.unwrap().to_vec()
}

async fn foreign_project(pool: &Pool) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Other attachment project')",
            &[&Uuid::parse_str(FOREIGN_PROJECT).unwrap()],
        )
        .await
        .unwrap();
}

async fn install_renewal_trigger(database: &RunDatabase, action: &'static str) {
    let url = database.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut owner = connect_readwrite_without_grant(&url).unwrap();
        owner
            .batch_execute(&format!(
            "CREATE FUNCTION attachment_fixture.on_renewal() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN
                 {action}
               END;
             $$;
             CREATE TRIGGER fixture_on_renewal BEFORE UPDATE ON chat_attachments FOR EACH ROW
             WHEN (OLD.claim_token IS NOT NULL AND OLD.claim_token = NEW.claim_token)
             EXECUTE FUNCTION attachment_fixture.on_renewal();"
        ))
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn content_matches_python() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    check_content_fixture(&family, &pool, &attachment, "/api/chat/attachments").await;
}

#[tokio::test]
async fn canonical_content_matches_python_streaming() {
    let (_database, pool) = database().await.expect("the isolated test hub is required");
    let fixture = Fixture::new();
    let mut attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let legacy_root = fixture.files.join("_personal/attachments");
    let canonical_root = fixture.files.join("attachments");
    fs::rename(&legacy_root, &canonical_root).unwrap();
    attachment.path = canonical_root.join(attachment.path.strip_prefix(legacy_root).unwrap());
    let family = fixture
        .start_in_namespace(
            ProjectsNamespace::Hub,
            configured_limits(),
            Arc::clone(&pool),
        )
        .await;
    check_content_fixture(&family, &pool, &attachment, "/api/hub/chat/attachments").await;
}

#[tokio::test]
async fn attachment_content_decodes_the_identifier_once() {
    let (_database, pool) = database().await.expect("the isolated test hub is required");
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let id = attachment.id;
    let content = |segment: &str| {
        request(
            Method::GET,
            &format!("/api/chat/attachments/{segment}/content"),
            Body::empty(),
            Caller::BreakGlass,
        )
    };

    for segment in [
        format!("%257B{id}%257D"),
        format!("{id}%2Fcontent"),
        "%FF".into(),
    ] {
        assert_eq!(
            json_response(serve(&family, content(&segment)).await).await,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": "Invalid attachment_id"})
            ),
            "{segment}"
        );
    }

    for segment in [
        id.to_string(),
        id.simple().to_string(),
        id.urn().to_string(),
        format!("%7B{id}%7D"),
    ] {
        let response = serve(&family, content(&segment)).await;
        assert_eq!(response.status(), StatusCode::OK, "{segment}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_stream(response, BYTES).await;
    }
}

async fn assert_stream(response: Response<Body>, mut expected: &[u8]) {
    let mut stream = response.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        let (prefix, suffix) = expected
            .split_at_checked(chunk.len())
            .expect("stream exceeds fixture");
        assert_eq!(chunk.as_ref(), prefix);
        expected = suffix;
    }
    assert!(expected.is_empty(), "stream ended short of the fixture");
}

async fn check_content_fixture(
    family: &dyn RouteFamily<()>,
    pool: &Pool,
    attachment: &Attachment,
    prefix: &str,
) {
    let content = || {
        request(
            Method::GET,
            &format!("{prefix}/{}/content", attachment.id),
            Body::empty(),
            Caller::BreakGlass,
        )
    };

    let mut range = content();
    range
        .headers_mut()
        .insert(header::RANGE, "bytes=2-5".parse().unwrap());
    range
        .headers_mut()
        .insert(header::IF_RANGE, LAST_MODIFIED.parse().unwrap());
    let response = serve(family, range).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-5/16");
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "4");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "inline; filename=\"pixel.png\""
    );
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()[header::LAST_MODIFIED], LAST_MODIFIED);
    assert_eq!(response.headers()[header::ETAG], ETAG);
    assert_stream(response, &BYTES[2..6]).await;

    let mut conditional = content();
    conditional
        .headers_mut()
        .insert(header::IF_NONE_MATCH, ETAG.parse().unwrap());
    conditional
        .headers_mut()
        .insert(header::RANGE, "bytes=2-5".parse().unwrap());
    conditional
        .headers_mut()
        .insert(header::IF_RANGE, "\"stale\"".parse().unwrap());
    let response = serve(family, conditional).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "16");
    assert!(response.headers().get(header::CONTENT_RANGE).is_none());
    assert_stream(response, BYTES).await;

    let mut malformed = content();
    malformed
        .headers_mut()
        .insert(header::RANGE, "items=2-5".parse().unwrap());
    let response = serve(family, malformed).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_stream(response, b"Only support bytes range").await;

    let mut unsatisfiable = content();
    unsatisfiable
        .headers_mut()
        .insert(header::RANGE, "bytes=16-".parse().unwrap());
    let response = serve(family, unsatisfiable).await;
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */16");
    assert_stream(response, b"").await;

    fs::remove_file(&attachment.path).unwrap();
    assert_eq!(
        json_response(serve(family, content()).await).await,
        (
            StatusCode::NOT_FOUND,
            json!({"detail": "Attachment content not found"})
        )
    );
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET published = FALSE WHERE id = $1",
            &[&attachment.id],
        )
        .await
        .unwrap();
    assert_eq!(
        json_response(serve(family, content()).await).await,
        (
            StatusCode::NOT_FOUND,
            json!({"detail": "Attachment not found"})
        )
    );
}

#[tokio::test]
async fn compare_rejects_attachment_delete_success_while_row_remains() {
    let (_database, pool) = database().await.expect("the isolated test hub is required");
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let family: &dyn RouteFamily<()> = &family;
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let mut delete = attachment.delete(Caller::BreakGlass);
    *delete.uri_mut() = format!("/api/hub/chat/attachments/{}", attachment.id)
        .parse()
        .unwrap();
    let (parts, _) = delete.into_parts();

    assert!(matches!(
        family
            .check_proxied(&parts, b"", StatusCode::OK, br#"{"ok":true}"#)
            .await,
        ProxiedCheck::Mismatch(_)
    ));
    assert_eq!(attachment.claim(&pool).await, Some(None));
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
}

#[tokio::test]
async fn delete_matches_python() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET message_id = 'fixture-message' WHERE id = $1",
            &[&attachment.id],
        )
        .await
        .unwrap();
    assert_eq!(
        json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
        (
            StatusCode::CONFLICT,
            json!({"detail": "Only unbound queued attachments can be deleted"})
        )
    );
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
    assert_eq!(attachment.claim(&pool).await, Some(None));

    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET message_id = NULL WHERE id = $1",
            &[&attachment.id],
        )
        .await
        .unwrap();
    assert_eq!(
        json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert!(!attachment.path.exists());
    assert_eq!(attachment.claim(&pool).await, None);
    assert_eq!(
        json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
        (
            StatusCode::NOT_FOUND,
            json!({"detail": "Attachment not found"})
        )
    );

    let missing = Attachment::seed(&fixture, &pool, PROJECT).await;
    fs::remove_file(&missing.path).unwrap();
    let leftover = missing.path.with_file_name("pixel.png.tmp");
    fs::write(&leftover, b"unfinished upload").unwrap();
    assert_eq!(
        json_response(serve(&family, missing.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert_eq!(missing.claim(&pool).await, None);
    assert!(!leftover.exists());
}

#[tokio::test]
async fn attachment_claim_and_identity_hold() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let foreign_claim = Uuid::new_v4();
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET claim_token = $2, claimed_at = now() WHERE id = $1",
            &[&attachment.id, &foreign_claim],
        )
        .await
        .unwrap();
    assert_eq!(
        json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
        (
            StatusCode::CONFLICT,
            json!({"detail": "Only unbound queued attachments can be deleted"})
        )
    );
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
    assert_eq!(attachment.claim(&pool).await, Some(Some(foreign_claim)));

    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET claimed_at = now() - interval '2 minutes' WHERE id = $1",
            &[&attachment.id],
        )
        .await
        .unwrap();
    assert_eq!(
        json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert_eq!(attachment.claim(&pool).await, None);
    assert!(!attachment.path.exists());

    let failed = Attachment::seed(&fixture, &pool, PROJECT).await;
    fs::remove_file(&failed.path).unwrap();
    fs::create_dir(&failed.path).unwrap();
    let child = failed.path.join("keep");
    fs::write(&child, b"retained").unwrap();
    assert_eq!(
        json_response(serve(&family, failed.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": false}))
    );
    assert_eq!(failed.claim(&pool).await, Some(None));
    assert_eq!(fs::read(child).unwrap(), b"retained");
}

#[tokio::test]
async fn held_descriptor_waiver_is_narrow() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture.start(None, configured_limits(), Some(pool)).await;
    let mut request = attachment.content(Caller::BreakGlass);
    request
        .headers_mut()
        .insert(header::RANGE, "bytes=8-15".parse().unwrap());
    let response = serve(&family, request).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 8-15/16");

    let directory = attachment.path.parent().unwrap();
    let retired = directory.with_extension("retired");
    fs::rename(directory, &retired).unwrap();
    fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
    fs::write(&attachment.path, b"\x89PNG\r\n\x1a\nreplaced").unwrap();
    assert_eq!(body(response).await, &BYTES[8..]);

    let next = serve(&family, attachment.content(Caller::BreakGlass)).await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(body(next).await, b"\x89PNG\r\n\x1a\nreplaced");
}

#[tokio::test]
async fn delete_refuses_when_claim_renewal_fails() {
    let Some((database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    // Make the renewal update affect zero rows while allowing acquisition and release.
    install_renewal_trigger(&database, "RETURN NULL;").await;

    let response = serve(&family, attachment.delete(Caller::BreakGlass)).await;
    assert_eq!(
        json_response(response).await,
        (StatusCode::OK, json!({"ok": false}))
    );
    assert!(attachment.claim(&pool).await.is_some());
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
}

#[tokio::test]
async fn delete_leaves_the_replacement_and_releases_the_claim() {
    let Some((database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    install_renewal_trigger(
        &database,
        "PERFORM pg_advisory_xact_lock(25990); RETURN NEW;",
    )
    .await;
    let blocker = pool.get().await.unwrap();
    blocker
        .query_one("SELECT pg_advisory_lock(25990)", &[])
        .await
        .unwrap();

    let request = serve(&family, attachment.delete(Caller::BreakGlass));
    tokio::pin!(request);
    // The renewal runs after opening the admitted file and before unlinking it.
    let wait_for_renewal = async {
        let mut observations = tokio::time::interval(Duration::from_millis(10));
        loop {
            observations.tick().await;
            let waiting: bool = blocker
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                   WHERE locktype = 'advisory' AND NOT granted
                     AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
        }
    };
    let (early, retired) = tokio::select! {
        response = &mut request => (Some(response), None),
        () = wait_for_renewal => {
            let retired = attachment.path.with_extension("retired");
            fs::rename(&attachment.path, &retired).unwrap();
            fs::write(&attachment.path, b"replacement").unwrap();
            (None, Some(retired))
        }
    };
    let unlocked: bool = blocker
        .query_one("SELECT pg_advisory_unlock(25990)", &[])
        .await
        .unwrap()
        .get(0);
    assert!(unlocked);
    drop(blocker);
    let response = match early {
        Some(response) => response,
        None => request.await,
    };
    assert_eq!(
        json_response(response).await,
        (StatusCode::OK, json!({"ok": false}))
    );
    assert_eq!(fs::read(&attachment.path).unwrap(), b"replacement");
    assert_eq!(
        fs::read(retired.expect("DELETE must have reached claim renewal")).unwrap(),
        BYTES
    );
    assert_eq!(attachment.claim(&pool).await, Some(None));
}

#[tokio::test]
async fn linked_attachment_bytes_are_refused_and_retained() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    for name in ["symlink", "hard link"] {
        let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
        let target = attachment.path.with_extension("target");
        fs::rename(&attachment.path, &target).unwrap();
        if name == "symlink" {
            symlink(&target, &attachment.path).unwrap();
        } else {
            fs::hard_link(&target, &attachment.path).unwrap();
        }
        assert_eq!(
            json_response(serve(&family, attachment.content(Caller::BreakGlass)).await).await,
            (
                StatusCode::CONFLICT,
                json!({"detail": "Attachment storage unavailable"})
            ),
            "{name} content",
        );
        assert_eq!(
            json_response(serve(&family, attachment.delete(Caller::BreakGlass)).await).await,
            (StatusCode::OK, json!({"ok": false})),
            "{name} deletion",
        );
        assert_eq!(attachment.claim(&pool).await, Some(None), "{name} claim");
        assert_eq!(fs::read(&attachment.path).unwrap(), BYTES, "{name} entry");
        assert_eq!(fs::read(&target).unwrap(), BYTES, "{name} target");
    }
}

#[tokio::test]
async fn several_ranges_answer_one_multipart_body() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let content: Vec<u8> = (0..200_000_u32).map(|index| index as u8).collect();
    fs::write(&attachment.path, &content).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET mime_type = 'text/caf\u{e9}' WHERE id = $1",
            &[&attachment.id],
        )
        .await
        .unwrap();
    let family = fixture.start(None, configured_limits(), Some(pool)).await;

    let mut several = attachment.content(Caller::BreakGlass);
    several
        .headers_mut()
        .insert(header::RANGE, "bytes=100-199999,0-3".parse().unwrap());
    let response = serve(&family, several).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(response.headers().get(header::CONTENT_RANGE).is_none());
    let content_type = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
    let boundary = content_type
        .strip_prefix("multipart/byteranges; boundary=")
        .unwrap()
        .to_owned();
    assert_eq!(boundary.len(), 26);
    let length = response.headers()[header::CONTENT_LENGTH].clone();
    let body = to_bytes(response.into_body(), 300_000).await.unwrap();
    // Part headers are Latin-1, as in Python.
    let part = |range: &str| {
        [
            format!("--{boundary}\r\nContent-Type: ").as_bytes(),
            b"text/caf\xe9; charset=utf-8\r\n",
            format!("Content-Range: bytes {range}/200000\r\n\r\n").as_bytes(),
        ]
        .concat()
    };
    let expected = [
        &part("0-3")[..],
        &content[..4],
        b"\r\n",
        &part("100-199999"),
        &content[100..],
        format!("\r\n--{boundary}--").as_bytes(),
    ]
    .concat();
    assert!(body == expected, "the multipart body differs");
    assert_eq!(length.to_str().unwrap(), expected.len().to_string());

    let whole = serve(&family, attachment.content(Caller::BreakGlass)).await;
    assert_eq!(
        whole.headers()[header::CONTENT_TYPE].as_bytes(),
        b"text/caf\xe9; charset=utf-8"
    );
    assert_eq!(
        whole.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"pixel.png\""
    );
    assert!(to_bytes(whole.into_body(), 300_000).await.unwrap() == content);
}

/// Nothing is removed unless the file and a leftover `.tmp` beside it can both be opened.
#[tokio::test]
async fn delete_keeps_every_file_when_one_cannot_be_opened() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;

    let unreadable = Attachment::seed(&fixture, &pool, PROJECT).await;
    fs::set_permissions(&unreadable.path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        json_response(serve(&family, unreadable.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": false}))
    );
    assert_eq!(unreadable.claim(&pool).await, Some(None));
    fs::set_permissions(&unreadable.path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&unreadable.path).unwrap(), BYTES);

    let leftover = Attachment::seed(&fixture, &pool, PROJECT).await;
    let temporary = leftover.path.with_file_name("pixel.png.tmp");
    symlink(&unreadable.path, &temporary).unwrap();
    assert_eq!(
        json_response(serve(&family, leftover.delete(Caller::BreakGlass)).await).await,
        (StatusCode::OK, json!({"ok": false}))
    );
    assert_eq!(leftover.claim(&pool).await, Some(None));
    assert_eq!(fs::read(&leftover.path).unwrap(), BYTES);
    assert!(temporary.is_symlink());
}

#[tokio::test]
async fn confined_attachment_foreign_id_404() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    foreign_project(&pool).await;
    let fixture = Fixture::new();
    let own = Attachment::seed(&fixture, &pool, PROJECT).await;
    let foreign = Attachment::seed(&fixture, &pool, FOREIGN_PROJECT).await;
    let family = fixture.start(None, configured_limits(), Some(pool)).await;
    let own_response = serve(&family, own.content(confined_caller())).await;
    assert_eq!(own_response.status(), StatusCode::OK);
    assert_eq!(body(own_response).await, BYTES);

    // Opening the persisted foreign locator would yield a different 404.
    fs::remove_file(&foreign.path).unwrap();
    let mut request = foreign.content(confined_caller());
    *request.uri_mut() = format!(
        "/api/chat/attachments/{}/content?project_id={PROJECT}",
        foreign.id
    )
    .parse()
    .unwrap();
    assert_eq!(
        json_response(serve(&family, request).await).await,
        (StatusCode::NOT_FOUND, json!({"detail": "Not Found"}))
    );
}

#[tokio::test]
async fn unconfined_attachment_id_lookup_preserves_cross_project_access() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    foreign_project(&pool).await;
    let fixture = Fixture::new();
    let foreign = Attachment::seed(&fixture, &pool, FOREIGN_PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let caller = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: Uuid::new_v4().to_string(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    let response = serve(&family, foreign.content(caller.clone())).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await, BYTES);
    assert_eq!(
        json_response(serve(&family, foreign.delete(caller)).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert_eq!(foreign.claim(&pool).await, None);
    assert!(!foreign.path.exists());
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let request = attachment.delete(confined_caller());
    let scope = routes
        .browser_scope()
        .unwrap()
        .object_scope(request.method(), request.uri().path());
    let response = if scope == Some(ObjectScope::Refuse) {
        Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response()
    } else {
        serve(routes, request).await
    };
    assert_eq!(
        json_response(response).await,
        (
            StatusCode::FORBIDDEN,
            json!({"code": "browser_route_forbidden", "error": "Request rejected"})
        )
    );
    assert_eq!(fs::read(&attachment.path).unwrap(), BYTES);
    assert_eq!(attachment.claim(&pool).await, Some(None));
}

#[tokio::test]
async fn remote_content_preserves_status_range_and_hop_refusal() {
    let fixture = Fixture::new();
    let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let family = fixture
        .start(
            Some(socket.local_addr().unwrap()),
            configured_limits(),
            None,
        )
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let owner_calls = Arc::clone(&calls);
    let app = Router::new().fallback(move |request: Request<Body>| {
        owner_calls.fetch_add(1, Ordering::Relaxed);
        async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request.uri().path(),
                "/api/chat/attachments/owner-id/content"
            );
            assert!(request.headers().contains_key(HOP_HEADER));
            let response = Response::builder().header(header::ETAG, "\"owner-revision\"");
            if let Some(range) = request.headers().get(header::RANGE) {
                assert_eq!(range, "bytes=2-5");
                response
                    .status(206)
                    .header(header::CONTENT_RANGE, "bytes 2-5/16")
                    .body(Body::from(&BYTES[2..6]))
                    .unwrap()
            } else if let Some(tag) = request.headers().get(header::IF_NONE_MATCH) {
                assert_eq!(tag, "\"owner-revision\"");
                response.status(304).body(Body::empty()).unwrap()
            } else {
                response.status(200).body(Body::from(&BYTES[..])).unwrap()
            }
        }
    });
    let owner = tokio::spawn(async move {
        axum::serve(socket, app).await.unwrap();
    });

    let path = "/api/chat/attachments/owner-id/content";
    let new_request = || request(Method::GET, path, Body::empty(), Caller::BreakGlass);
    let mut range = new_request();
    range
        .headers_mut()
        .insert(header::RANGE, "bytes=2-5".parse().unwrap());
    let response = serve(&family, range).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-5/16");
    assert_eq!(body(response).await, &BYTES[2..6]);

    let response = serve(&family, new_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await, BYTES);

    let mut conditional = new_request();
    conditional
        .headers_mut()
        .insert(header::IF_NONE_MATCH, "\"owner-revision\"".parse().unwrap());
    let response = serve(&family, conditional).await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()[header::ETAG], "\"owner-revision\"");
    assert!(body(response).await.is_empty());

    assert_hop_refused(&family, new_request()).await;
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(fs::read_dir(&fixture.files).unwrap().count(), 0);
    owner.abort();
}

#[tokio::test]
async fn remote_delete_relays_with_object_and_hop_checks() {
    let fixture = Fixture::new();
    let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let family = fixture
        .start(
            Some(socket.local_addr().unwrap()),
            configured_limits(),
            None,
        )
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let owner_calls = Arc::clone(&calls);
    let app = Router::new().fallback(move |request: Request<Body>| {
        owner_calls.fetch_add(1, Ordering::Relaxed);
        async move {
            assert_eq!(request.method(), Method::DELETE);
            assert!(request.headers().contains_key(HOP_HEADER));
            let body = match request.uri().path() {
                "/api/chat/attachments/owner-id" => r#"{"ok":true}"#,
                "/api/chat/attachments/non-object" => "[]",
                path => panic!("unexpected owner path: {path}"),
            };
            ([(header::CONTENT_TYPE, "application/json")], body)
        }
    });
    let owner = tokio::spawn(async move {
        axum::serve(socket, app).await.unwrap();
    });
    let new_request = |id| {
        request(
            Method::DELETE,
            &format!("/api/chat/attachments/{id}"),
            Body::empty(),
            Caller::BreakGlass,
        )
    };
    assert_eq!(
        json_response(serve(&family, new_request("owner-id")).await).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert_eq!(
        json_response(serve(&family, new_request("non-object")).await).await,
        (
            StatusCode::BAD_GATEWAY,
            json!({"detail": "hub returned a non-object JSON body"})
        )
    );
    assert_hop_refused(&family, new_request("owner-id")).await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(fs::read_dir(&fixture.files).unwrap().count(), 0);
    owner.abort();
}

async fn assert_hop_refused(family: &dyn RouteFamily<()>, mut request: Request<Body>) {
    request
        .headers_mut()
        .insert(HOP_HEADER, "1".parse().unwrap());
    assert_eq!(
        json_response(serve(family, request).await).await,
        (
            StatusCode::CONFLICT,
            json!({"detail": {"error": "hop_refused", "message": "repeated files proxy hop"}})
        )
    );
}

#[tokio::test]
async fn owner_cleanup_removes_a_conversations_message_bound_attachment() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, PROJECT).await;
    let conversation = "owner-cleanup-conversation";
    let message = Uuid::new_v4();
    let connection = pool.get().await.unwrap();
    connection
        .execute(
            "INSERT INTO chat_messages (id, conversation_id, role, seq) \
             VALUES ($1, $2, 'user', 1)",
            &[&message, &conversation],
        )
        .await
        .unwrap();
    connection
        .execute(
            "UPDATE chat_attachments SET message_id = $2 WHERE id = $1",
            &[&attachment.id, &message.to_string()],
        )
        .await
        .unwrap();
    drop(connection);
    let owner = AttachmentOwner {
        pool: &pool,
        files_home: Some(&fixture.files),
        namespace: AttachmentNamespace::Legacy,
    };
    let outcome = remove_owned_attachment(
        &owner,
        attachment.id,
        Uuid::parse_str(PROJECT).unwrap(),
        CleanupScope::Conversation {
            conversation_id: conversation,
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome, CleanupOutcome::Removed);
    assert_eq!(attachment.claim(&pool).await, None);
    assert!(!attachment.path.exists());
}

#[tokio::test]
async fn owner_cleanup_does_not_remove_another_projects_attachment() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    foreign_project(&pool).await;
    let fixture = Fixture::new();
    let attachment = Attachment::seed(&fixture, &pool, FOREIGN_PROJECT).await;
    let conversation = "owner-cleanup-foreign-project";
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET conversation_id = $2 WHERE id = $1",
            &[&attachment.id, &conversation],
        )
        .await
        .unwrap();
    let owner = AttachmentOwner {
        pool: &pool,
        files_home: Some(&fixture.files),
        namespace: AttachmentNamespace::Legacy,
    };
    let outcome = remove_owned_attachment(
        &owner,
        attachment.id,
        Uuid::parse_str(PROJECT).unwrap(),
        CleanupScope::Conversation {
            conversation_id: conversation,
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome, CleanupOutcome::Missing);
    assert_eq!(attachment.claim(&pool).await, Some(None));
    assert_eq!(fs::read(attachment.path).unwrap(), BYTES);
}

#[tokio::test]
async fn owner_cleanup_clear_rechecks_the_session_and_live_lease() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let queued = Attachment::seed(&fixture, &pool, PROJECT).await;
    let leased = Attachment::seed(&fixture, &pool, PROJECT).await;
    let outside = tempfile::tempdir().unwrap();
    let outside_path = outside.path().join(NAME);
    fs::write(&outside_path, BYTES).unwrap();
    let project = Uuid::parse_str(PROJECT).unwrap();
    let machine = Uuid::parse_str(MACHINE).unwrap();
    let session = Uuid::new_v4();
    let token = Uuid::new_v4();
    let connection = pool.get().await.unwrap();
    connection
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
             VALUES ($1, 'owner-cleanup-session', $2, 'claude', $3)",
            &[&session, &machine, &project],
        )
        .await
        .unwrap();
    connection
        .execute(
            "UPDATE chat_attachments SET target_session_id = $2, local_path = $3 WHERE id = $1",
            &[&queued.id, &session, &outside_path.to_str().unwrap()],
        )
        .await
        .unwrap();
    connection
        .execute(
            "UPDATE chat_attachments SET target_session_id = $2, claim_token = $3, \
             claimed_at = clock_timestamp() WHERE id = $1",
            &[&leased.id, &session, &token],
        )
        .await
        .unwrap();
    drop(connection);
    let owner = AttachmentOwner {
        pool: &pool,
        files_home: Some(&fixture.files),
        namespace: AttachmentNamespace::Legacy,
    };
    let scope = |target_session_id| CleanupScope::Clear {
        conversation_id: "owner-cleanup-clear",
        target_session_id,
    };
    let unselected = remove_owned_attachment(&owner, queued.id, project, scope(None))
        .await
        .unwrap();
    let held = remove_owned_attachment(&owner, leased.id, project, scope(Some(session)))
        .await
        .unwrap();
    let selected = remove_owned_attachment(&owner, queued.id, project, scope(Some(session)))
        .await
        .unwrap();

    assert_eq!(
        (unselected, held, selected),
        (
            CleanupOutcome::Ineligible,
            CleanupOutcome::Refused,
            CleanupOutcome::Removed,
        )
    );
    assert_eq!(queued.claim(&pool).await, None);
    assert_eq!(leased.claim(&pool).await, Some(Some(token)));
    assert!(!queued.path.exists());
    assert_eq!(fs::read(leased.path).unwrap(), BYTES);
    assert_eq!(fs::read(outside_path).unwrap(), BYTES);
}

#[tokio::test]
async fn owner_cleanup_rechecks_staleness_in_the_canonical_namespace() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let fresh = Attachment::seed(&fixture, &pool, PROJECT).await;
    let old = Attachment::seed(&fixture, &pool, PROJECT).await;
    let source = fixture.files.join("_personal/attachments");
    let destination = fixture.files.join("attachments");
    fs::rename(&source, &destination).unwrap();
    let fresh_path = destination.join(fresh.path.strip_prefix(&source).unwrap());
    let old_path = destination.join(old.path.strip_prefix(&source).unwrap());
    let old_locator = old_path.strip_prefix(&fixture.files).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET created_at = clock_timestamp() - interval '2 days', \
             local_path = $2 WHERE id = $1",
            &[&old.id, &old_locator.to_str().unwrap()],
        )
        .await
        .unwrap();
    let owner = AttachmentOwner {
        pool: &pool,
        files_home: Some(&fixture.files),
        namespace: AttachmentNamespace::Canonical,
    };
    let cutoff = chrono::Utc::now() - chrono::TimeDelta::days(1);
    let project = Uuid::parse_str(PROJECT).unwrap();
    let fresh_outcome = remove_owned_attachment(
        &owner,
        fresh.id,
        project,
        CleanupScope::StaleUpload { cutoff },
    )
    .await
    .unwrap();
    let old_outcome = remove_owned_attachment(
        &owner,
        old.id,
        project,
        CleanupScope::StaleUpload { cutoff },
    )
    .await
    .unwrap();

    assert_eq!(fresh_outcome, CleanupOutcome::Ineligible);
    assert_eq!(old_outcome, CleanupOutcome::Removed);
    assert_eq!(fresh.claim(&pool).await, Some(None));
    assert_eq!(old.claim(&pool).await, None);
    assert_eq!(fs::read(fresh_path).unwrap(), BYTES);
    assert!(!old_path.exists());
}

#[tokio::test]
async fn owner_cleanup_retries_an_expired_upload_after_a_file_refusal() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let old = Attachment::seed(&fixture, &pool, PROJECT).await;
    let outside = tempfile::tempdir().unwrap();
    let outside_path = outside.path().join(NAME);
    fs::write(&outside_path, BYTES).unwrap();
    let temp_path = old.path.with_file_name(format!("{NAME}.tmp"));
    symlink(&outside_path, &temp_path).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET published = FALSE, claim_token = $2, \
             claimed_at = clock_timestamp() - interval '2 days' WHERE id = $1",
            &[&old.id, &Uuid::new_v4()],
        )
        .await
        .unwrap();
    let owner = AttachmentOwner {
        pool: &pool,
        files_home: Some(&fixture.files),
        namespace: AttachmentNamespace::Legacy,
    };
    let cutoff = chrono::Utc::now() - chrono::TimeDelta::days(1);
    let project = Uuid::parse_str(PROJECT).unwrap();

    let first = remove_owned_attachment(
        &owner,
        old.id,
        project,
        CleanupScope::StaleUpload { cutoff },
    )
    .await;
    assert!(first.is_err());
    assert_eq!(fs::read(&old.path).unwrap(), BYTES);
    assert_eq!(old.claim(&pool).await, Some(None));

    fs::remove_file(temp_path).unwrap();
    let retry = remove_owned_attachment(
        &owner,
        old.id,
        project,
        CleanupScope::StaleUpload { cutoff },
    )
    .await
    .unwrap();
    assert_eq!(retry, CleanupOutcome::Removed);
    assert_eq!(old.claim(&pool).await, None);
    assert!(!old.path.exists());
    assert_eq!(fs::read(outside_path).unwrap(), BYTES);
}
