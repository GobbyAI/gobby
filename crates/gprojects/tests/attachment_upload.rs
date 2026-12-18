//! Attachment upload parity through the Projects family and an isolated hub.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::{StreamExt, stream};
use gobby_core::admission::{Admission, Caller, Confinement, ObjectScope, Refusal};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::{PERSONAL_PROJECT_ID, find_project_root, read_project_id};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::schema::SchemaRunner;
use gobby_projects::ProjectsFamily;
use gobby_projects::files_owner::FilesOwner;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;

const UPLOAD: &str = "/api/chat/attachments";
const LIMITS: &str = "/api/chat/attachments/limits";
pub(super) const PROJECT: &str = "cf857580-e62a-548b-bfef-90be1a5fc6fc";
pub(super) const MACHINE: &str = "be158faf-4266-40d5-91fd-75e7167f2bd8";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
const BOUNDARY: &str = "proj2-upload-boundary";
const CONTENT_TYPE: &str = "multipart/form-data; boundary=proj2-upload-boundary";
// Same deadline as the daemon's loopback HTTP test fixtures.
const HTTP_DEADLINE: Duration = Duration::from_secs(10);

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        panic!("attachment upload must not publish session frames")
    }
}

/// Sends each relayed request to the owner's socket, as the daemon's hub relay does.
struct SocketOwner {
    address: SocketAddr,
    client: Client<HttpConnector, Body>,
}

impl FilesOwner for SocketOwner {
    fn forward(&self, mut request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        let uri = format!("http://{}{}", self.address, request.uri().path());
        *request.uri_mut() = uri.parse().unwrap();
        let answer = self.client.request(request);
        Box::pin(async move { answer.await.unwrap().map(Body::new) })
    }
}

pub(super) struct Fixture {
    _directory: TempDir,
    home: PathBuf,
    pub(super) files: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let files = home.join("files");
        fs::DirBuilder::new().mode(0o700).create(&files).unwrap();
        fs::write(home.join("machine_id"), MACHINE).unwrap();
        Self {
            _directory: directory,
            home,
            files,
        }
    }

    pub(super) async fn start(
        &self,
        owner: Option<SocketAddr>,
        epoch: ConfigEpoch,
        pool: Option<Arc<Pool>>,
    ) -> ProjectsFamily {
        self.start_with_publisher(owner, epoch, pool, Arc::new(NoFrames))
            .await
    }

    pub(super) async fn start_with_publisher(
        &self,
        owner: Option<SocketAddr>,
        epoch: ConfigEpoch,
        pool: Option<Arc<Pool>>,
        publisher: Arc<dyn FramePublisher>,
    ) -> ProjectsFamily {
        self.start_family(
            ProjectsFamily::new(),
            owner,
            epoch,
            pool,
            publisher,
            Extensions::new(),
        )
        .await
    }

    /// Starts a local family whose context carries `extensions`, such as a shared service.
    pub(super) async fn start_with_extensions(
        &self,
        epoch: ConfigEpoch,
        pool: Arc<Pool>,
        extensions: Extensions,
    ) -> ProjectsFamily {
        self.start_family(
            ProjectsFamily::new(),
            None,
            epoch,
            Some(pool),
            Arc::new(NoFrames),
            extensions,
        )
        .await
    }

    pub(super) async fn start_in_namespace(
        &self,
        namespace: gobby_projects::ProjectsNamespace,
        epoch: ConfigEpoch,
        pool: Arc<Pool>,
    ) -> ProjectsFamily {
        self.start_family(
            ProjectsFamily::with_namespace(namespace),
            None,
            epoch,
            Some(pool),
            Arc::new(NoFrames),
            Extensions::new(),
        )
        .await
    }

    async fn start_family(
        &self,
        family: ProjectsFamily,
        owner: Option<SocketAddr>,
        epoch: ConfigEpoch,
        pool: Option<Arc<Pool>>,
        publisher: Arc<dyn FramePublisher>,
        mut extensions: Extensions,
    ) -> ProjectsFamily {
        let path = serde_json::to_string(self.files.to_str().unwrap()).unwrap();
        // A remote bootstrap with a files_home is refused.
        let bootstrap = match owner {
            Some(address) => format!("datastore_mode: remote\nhub_daemon_url: http://{address}\n"),
            None => format!("datastore_mode: local\nfiles_home: {path}\n"),
        };
        fs::write(self.home.join("bootstrap.yaml"), bootstrap).unwrap();
        if let Some(address) = owner {
            let client = Client::builder(TokioExecutor::new()).build_http();
            let owner: Arc<dyn FilesOwner> = Arc::new(SocketOwner { address, client });
            extensions.insert(owner);
        }
        let (config_publisher, config) = config_channel(epoch);
        let context = FamilyContext::new(ContextParts {
            publisher,
            backend: None,
            lease: None,
            budget: None,
            serve_pool: pool,
            config,
            home: self.home.clone(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let routes: &dyn RouteFamily<()> = &family;
        routes.start(&context).await.unwrap();
        family
    }
}

pub(super) async fn database() -> Option<(RunDatabase, Arc<Pool>)> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: isolated test hub DATABASE_URL is unset");
            return None;
        }
        Err(error) => panic!("invalid isolated test hub: {error}"),
    };
    let database = tokio::task::spawn_blocking(move || {
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).unwrap();
        let database = start_run_database(&guard).unwrap();
        assert!(
            database.name().is_some(),
            "attachment tests require an owned database"
        );
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client
            .batch_execute("CREATE SCHEMA attachment_fixture")
            .unwrap();
        SchemaRunner::new(&mut client, "public")
            .unwrap()
            .with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()
            .unwrap();
        database
    })
    .await
    .unwrap();
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-attachment-upload-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let connection = pool.get().await.unwrap();
    connection
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{MACHINE}', 'attachment@example.test', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{MACHINE}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Fixture');"
        ))
        .await
        .unwrap();
    Some((database, pool))
}

pub(super) fn configured_limits() -> ConfigEpoch {
    let values = json!({
        "chat.attachment_max_file_bytes": 16,
        "chat.attachment_max_files_per_message": 2,
        "chat.attachment_max_total_bytes_per_message": 32,
    });
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    }
}

pub(super) fn request(method: Method, path: &str, body: Body, caller: Caller) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(body)
        .unwrap();
    request.extensions_mut().insert(Admission::Admitted(caller));
    request
}

pub(super) fn confined_caller() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: MACHINE.into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn upload(body: Body, caller: Caller) -> Request<Body> {
    let mut request = request(Method::POST, UPLOAD, body, caller);
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, CONTENT_TYPE.parse().unwrap());
    request
}

fn multipart(filename: &str, mime: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{PROJECT}\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

pub(super) async fn json_response(response: Response<Body>) -> (StatusCode, Value) {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 16 * 1024).await.unwrap();
    (parts.status, serde_json::from_slice(&bytes).unwrap())
}

async fn reply(family: &dyn RouteFamily<()>, request: Request<Body>) -> (StatusCode, Value) {
    let peer = SocketAddr::from(([127, 0, 0, 1], 0));
    let claimed = family
        .route_claims()
        .iter()
        .any(|claim| claim.matches(request.method(), request.uri().path(), false));
    let response = family
        .serve_claim(&(), peer, request)
        .await
        .expect_err("Projects must answer the test route");
    assert!(
        !response.status().is_success() || claimed,
        "successful native response must own the route"
    );
    json_response(response).await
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

#[tokio::test]
async fn limits_match_python() {
    let fixture = Fixture::new();
    for (owner, epoch, expected) in [
        (None, configured_limits(), 16),
        (None, ConfigEpoch::unpublished(), 100_000_000),
        (
            Some(SocketAddr::from(([127, 0, 0, 1], 1))),
            configured_limits(),
            16,
        ),
    ] {
        let family = fixture.start(owner, epoch, None).await;
        assert_eq!(
            reply(
                &family,
                request(Method::GET, LIMITS, Body::empty(), Caller::BreakGlass)
            )
            .await,
            (StatusCode::OK, json!({"max_file_bytes": expected}))
        );
    }
}

#[tokio::test]
async fn upload_matches_python() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let id = check_upload_fixture(&family, &fixture, &pool, UPLOAD, "_personal/attachments").await;
    assert!(uuid::Uuid::parse_str(&id).is_ok());
}

#[tokio::test]
async fn compare_verifies_attachment_upload_without_replaying() {
    use gobby_core::route_family::ProxiedCheck;

    let (_database, pool) = database().await.expect("the isolated test hub is required");
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let body = multipart("pixel.png", "image/png", PNG);
    let (status, answer) =
        reply(routes, upload(Body::from(body.clone()), Caller::BreakGlass)).await;
    assert_eq!(status, StatusCode::OK, "PNG upload: {answer}");
    assert_eq!(attachment_count(&pool).await, 1);
    let files = stored_files(&fixture.files);
    assert_eq!(files.len(), 1);
    let stored = &files[0];
    assert_eq!(fs::read(stored).unwrap(), PNG);

    let (parts, _) = upload(Body::empty(), Caller::BreakGlass).into_parts();
    let refused = routes
        .check_proxied(&parts, &body, StatusCode::PAYLOAD_TOO_LARGE, b"{}")
        .await;
    assert!(matches!(refused, ProxiedCheck::Skipped), "{refused:?}");

    let response = serde_json::to_vec(&answer).unwrap();
    let check = routes.check_proxied(&parts, &body, status, &response).await;
    assert!(
        matches!(check, ProxiedCheck::Verified),
        "POST {UPLOAD}: {check:?}"
    );
    assert_eq!(attachment_count(&pool).await, 1);
    assert_eq!(stored_files(&fixture.files), files);
    assert_eq!(fs::read(stored).unwrap(), PNG);

    let mut wrong = answer;
    wrong["size_bytes"] = json!(PNG.len() + 1);
    let wrong = serde_json::to_vec(&wrong).unwrap();
    let check = routes.check_proxied(&parts, &body, status, &wrong).await;
    assert!(
        matches!(check, ProxiedCheck::Mismatch(_)),
        "wrong reply: {check:?}"
    );

    fs::write(stored, &PNG[..PNG.len() - 1]).unwrap();
    let check = routes.check_proxied(&parts, &body, status, &response).await;
    assert!(
        matches!(check, ProxiedCheck::Mismatch(_)),
        "wrong stored size: {check:?}"
    );
    assert_eq!(attachment_count(&pool).await, 1);
    assert_eq!(stored_files(&fixture.files), files);
    assert_eq!(fs::read(stored).unwrap(), &PNG[..PNG.len() - 1]);
}

#[tokio::test]
async fn canonical_upload_and_delete_match_python_state() {
    let (_database, pool) = database().await.expect("the isolated test hub is required");
    let fixture = Fixture::new();
    let family = fixture
        .start_in_namespace(
            gobby_projects::ProjectsNamespace::Hub,
            configured_limits(),
            Arc::clone(&pool),
        )
        .await;
    let prefix = "/api/hub/chat/attachments";
    let id = check_upload_fixture(&family, &fixture, &pool, prefix, "attachments").await;
    let uri = format!("{prefix}/{id}");
    let delete = || request(Method::DELETE, &uri, Body::empty(), Caller::BreakGlass);
    let stored_path = fixture
        .files
        .join(format!("attachments/{PROJECT}/{}/{id}/pixel.png", &id[..2]));
    let attachment_id = uuid::Uuid::parse_str(&id).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET message_id = 'fixture-message' WHERE id = $1",
            &[&attachment_id],
        )
        .await
        .unwrap();
    assert_eq!(
        reply(&family, delete()).await,
        (
            StatusCode::CONFLICT,
            json!({"detail": "Only unbound queued attachments can be deleted"}),
        )
    );
    assert_eq!(attachment_count(&pool).await, 1);
    assert_eq!(fs::read(&stored_path).unwrap(), PNG);
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET message_id = NULL WHERE id = $1",
            &[&attachment_id],
        )
        .await
        .unwrap();

    assert_eq!(
        reply(&family, delete()).await,
        (StatusCode::OK, json!({"ok": true}))
    );
    assert_eq!(attachment_count(&pool).await, 0);
    assert!(stored_files(&fixture.files).is_empty());

    let routes: &dyn RouteFamily<()> = &family;
    let (parts, _) = delete().into_parts();
    assert_eq!(
        routes
            .check_proxied(&parts, b"", StatusCode::OK, br#"{"ok":true}"#)
            .await,
        gobby_core::route_family::ProxiedCheck::Skipped,
    );
    assert_eq!(attachment_count(&pool).await, 0);
    assert!(stored_files(&fixture.files).is_empty());
}

async fn check_upload_fixture(
    family: &dyn RouteFamily<()>,
    fixture: &Fixture,
    pool: &Pool,
    prefix: &str,
    layout: &str,
) -> String {
    let upload_png = |bytes: &[u8]| {
        let mut put = upload(
            Body::from(multipart("pixel.png", "image/png", bytes)),
            Caller::BreakGlass,
        );
        *put.uri_mut() = prefix.parse().unwrap();
        put
    };
    let (status, mut body) = reply(family, upload_png(PNG)).await;
    assert_eq!(status, StatusCode::OK, "PNG upload: {body}");
    let id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 36);
    let fields = body.as_object_mut().unwrap();
    for key in ["created_at", "updated_at"] {
        assert!(!fields.remove(key).unwrap().as_str().unwrap().is_empty());
    }
    assert_eq!(
        body,
        json!({
            "id": id, "project_id": PROJECT, "draft_id": null, "conversation_id": null,
            "message_id": null, "target_session_id": null, "filename": "pixel.png",
            "mime_type": "image/png", "size_bytes": 16,
            "content_url": format!("{prefix}/{id}/content"), "bound_at": null,
        })
    );
    let row = pool.get().await.unwrap().query_one(
        "SELECT id::text, project_id::text, filename, mime_type, size_bytes, local_path, published,
                claim_token IS NULL AND claimed_at IS NULL AS lease_released FROM chat_attachments", &[],
    ).await.unwrap();
    let locator = format!("{layout}/{PROJECT}/{}/{id}/pixel.png", &id[..2]);
    assert_eq!(row.get::<_, String>("id"), id);
    assert_eq!(row.get::<_, String>("project_id"), PROJECT);
    assert_eq!(row.get::<_, String>("filename"), "pixel.png");
    assert_eq!(row.get::<_, String>("mime_type"), "image/png");
    assert_eq!(row.get::<_, i32>("size_bytes"), 16);
    assert_eq!(row.get::<_, String>("local_path"), locator);
    assert!(row.get::<_, bool>("published"));
    assert!(row.get::<_, bool>("lease_released"));
    assert_eq!(stored_files(&fixture.files), [fixture.files.join(&locator)]);
    assert_eq!(fs::read(fixture.files.join(&locator)).unwrap(), PNG);

    let mut oversized = PNG.to_vec();
    oversized.push(0);
    assert_eq!(
        reply(family, upload_png(&oversized)).await,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"detail": "Attachment exceeds configured 16 byte limit"})
        )
    );
    assert_eq!(attachment_count(pool).await, 1);
    assert_eq!(stored_files(&fixture.files), [fixture.files.join(locator)]);
    id
}

#[tokio::test]
async fn form_fields_choose_the_project() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let form = |project: Option<&str>, file: bool| {
        let mut body = String::new();
        let mut field = |disposition: &str, value: &str| {
            body.push_str(&format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; {disposition}\r\n\r\n{value}\r\n"
            ));
        };
        field("name=\"draft_id\"", "draft-1");
        if let Some(project) = project {
            field("name=\"project_id\"", project);
        }
        if file {
            field("name=\"file\"; filename=\"note.txt\"", "note");
        }
        body.push_str(&format!("--{BOUNDARY}--\r\n"));
        upload(Body::from(body), Caller::BreakGlass)
    };
    let refused = |detail: &str| (StatusCode::BAD_REQUEST, json!({ "detail": detail }));

    let no_file = reply(&family, form(Some(PROJECT), false)).await;
    assert_eq!(no_file, refused("file is required"));
    for unknown in ["not-a-project", MACHINE] {
        let outcome = reply(&family, form(Some(unknown), true)).await;
        assert_eq!(outcome, refused("Unknown project_id"));
    }
    assert_eq!(attachment_count(&pool).await, 0);

    // The daemon's own project is the default only while the hub holds it.
    let root = find_project_root(&std::env::current_dir().unwrap()).unwrap();
    let own = read_project_id(&root).unwrap();
    for expected in [PERSONAL_PROJECT_ID, own.as_str()] {
        let (status, body) = reply(&family, form(None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["project_id"], expected);
        assert_eq!(body["draft_id"], "draft-1");
        assert_eq!(body["mime_type"], "text/plain");
        pool.get()
            .await
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{own}', 'Own') ON CONFLICT DO NOTHING"
            ))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn publication_is_failure_atomic() {
    let Some((database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, ConfigEpoch::unpublished(), Some(Arc::clone(&pool)))
        .await;
    let url = database.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut fixture_owner = connect_readwrite_without_grant(&url).unwrap();
        fixture_owner.batch_execute(
            "CREATE FUNCTION attachment_fixture.replace_upload_lease() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN
                 NEW.claim_token := '27252e41-24d5-4061-a2c5-16727064e02a';
                 RETURN NEW;
               END;
             $$;
             CREATE TRIGGER fixture_replace_upload_lease BEFORE INSERT ON chat_attachments
               FOR EACH ROW EXECUTE FUNCTION attachment_fixture.replace_upload_lease();",
        ).unwrap();
    }).await.unwrap();

    let mut invalid = vec![b'?'; 513];
    invalid.push(0xff);
    let late_text = upload(
        Body::from(multipart("late.txt", "text/plain", &invalid)),
        Caller::BreakGlass,
    );
    assert_eq!(
        reply(&family, late_text).await,
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({"detail": "Uploaded file 'late.txt' is not valid UTF-8 text"}),
        )
    );
    assert!(stored_files(&fixture.files).is_empty());
    assert_eq!(attachment_count(&pool).await, 0);

    let png = upload(
        Body::from(multipart("pixel.png", "image/png", PNG)),
        Caller::BreakGlass,
    );
    assert_eq!(
        reply(&family, png).await,
        (
            StatusCode::INSUFFICIENT_STORAGE,
            json!({"detail": "Attachment storage unavailable"}),
        )
    );
    let row = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT published, claim_token::text FROM chat_attachments",
            &[],
        )
        .await
        .unwrap();
    assert!(!row.get::<_, bool>("published"));
    assert_eq!(
        row.get::<_, String>("claim_token"),
        "27252e41-24d5-4061-a2c5-16727064e02a"
    );
    assert!(stored_files(&fixture.files).is_empty());
}

#[tokio::test]
async fn remote_upload_preserves_stream_and_requires_object() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    for (owner_reply, expected) in [
        (
            json!({"id": "owner-attachment"}),
            (StatusCode::OK, json!({"id": "owner-attachment"})),
        ),
        (
            json!(["owner-attachment"]),
            (
                StatusCode::BAD_GATEWAY,
                json!({"detail": "hub returned a non-object JSON body"}),
            ),
        ),
    ] {
        let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let family = fixture
            .start(
                Some(socket.local_addr().unwrap()),
                configured_limits(),
                Some(Arc::clone(&pool)),
            )
            .await;
        let owner_read = Arc::new(Notify::new());
        let first_chunk = Arc::clone(&owner_read);
        let wire = multipart("pixel.png", "image/png", PNG);
        let expected_wire = wire.clone();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let first_chunk = Arc::clone(&first_chunk);
            let expected_wire = expected_wire.clone();
            let owner_reply = owner_reply.to_string();
            async move {
                assert_eq!(request.method(), Method::POST);
                assert_eq!(request.uri().path(), UPLOAD);
                assert_eq!(request.headers()[header::CONTENT_TYPE], CONTENT_TYPE);
                let mut stream = request.into_body().into_data_stream();
                let first = stream.next().await.unwrap().unwrap();
                assert!(!first.is_empty());
                assert!(expected_wire.starts_with(&first));
                first_chunk.notify_one();
                let mut received = first.to_vec();
                while let Some(chunk) = stream.next().await {
                    received.extend_from_slice(&chunk.unwrap());
                }
                assert_eq!(received, expected_wire);
                ([(header::CONTENT_TYPE, "application/json")], owner_reply)
            }
        });
        let owner = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let split = wire.len() / 2;
        let first = Bytes::copy_from_slice(&wire[..split]);
        let last = Bytes::copy_from_slice(&wire[split..]);
        let chunks = stream::iter([Ok::<_, Infallible>(first)]).chain(stream::once(async move {
            owner_read.notified().await;
            Ok(last)
        }));
        let request = upload(Body::from_stream(chunks), Caller::BreakGlass);
        let result = tokio::time::timeout(HTTP_DEADLINE, reply(&family, request)).await;
        owner.abort();
        assert!(owner.await.unwrap_err().is_cancelled());
        assert_eq!(
            result.expect("remote owner must see the first chunk before upload ends"),
            expected
        );
        assert!(stored_files(&fixture.files).is_empty());
        assert_eq!(attachment_count(&pool).await, 0);
    }
}

#[tokio::test]
async fn an_upload_without_its_services_is_refused_unread() {
    let fixture = Fixture::new();
    let family = fixture.start(None, configured_limits(), None).await;
    let polls = Arc::new(AtomicUsize::new(0));
    for (bootstrap, detail) in [
        (None, "database unavailable"),
        (
            Some("datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\n"),
            "files owner unavailable",
        ),
    ] {
        if let Some(bootstrap) = bootstrap {
            fs::write(fixture.home.join("bootstrap.yaml"), bootstrap).unwrap();
        }
        let body_polls = Arc::clone(&polls);
        let body = Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from(multipart("pixel.png", "image/png", PNG)))
        }));
        assert_eq!(
            reply(&family, upload(body, Caller::BreakGlass)).await,
            (StatusCode::SERVICE_UNAVAILABLE, json!({ "detail": detail }))
        );
        assert_eq!(polls.load(Ordering::Relaxed), 0);
        assert!(stored_files(&fixture.files).is_empty());
    }
}

#[tokio::test]
async fn confined_attachment_limits_are_served() {
    let fixture = Fixture::new();
    let family = fixture.start(None, configured_limits(), None).await;
    let routes: &dyn RouteFamily<()> = &family;
    for path in [LIMITS, "/api/hub/chat/attachments/limits"] {
        assert_eq!(
            reply(
                routes,
                request(Method::GET, path, Body::empty(), confined_caller())
            )
            .await,
            (StatusCode::OK, json!({"max_file_bytes": 16})),
        );
        assert_eq!(
            routes
                .browser_scope()
                .unwrap()
                .object_scope(&Method::GET, path),
            Some(ObjectScope::ProjectSelector),
        );
    }
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let fixture = Fixture::new();
    let family = fixture
        .start(None, configured_limits(), Some(Arc::clone(&pool)))
        .await;
    let routes: &dyn RouteFamily<()> = &family;
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = Arc::clone(&polls);
    let body = Body::from_stream(stream::once(async move {
        body_polls.fetch_add(1, Ordering::Relaxed);
        Ok::<_, Infallible>(Bytes::from(multipart("pixel.png", "image/png", PNG)))
    }));
    let request = upload(body, confined_caller());
    let scope = routes
        .browser_scope()
        .unwrap()
        .object_scope(request.method(), request.uri().path());
    let outcome = if scope == Some(ObjectScope::Refuse) {
        json_response(
            Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response(),
        )
        .await
    } else {
        reply(routes, request).await
    };
    assert_eq!(
        outcome,
        (
            StatusCode::FORBIDDEN,
            json!({"code": "browser_route_forbidden", "error": "Request rejected"})
        )
    );
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert!(stored_files(&fixture.files).is_empty());
    assert_eq!(attachment_count(&pool).await, 0);
}
