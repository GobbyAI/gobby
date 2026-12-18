//! Ordinary checkout mutations through the Projects route family.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, header};
use futures_util::stream;
use gobby_core::admission::{Caller, ObjectScope};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_projects::ProjectsFamily;
use gobby_projects::projects::register_admitted_checkout;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

const INIT: &str = "/api/projects/init";
const FOREIGN: &str = "21000000-0000-4000-8000-0000000000f9";

#[derive(Default)]
struct ProjectEvents(Mutex<Vec<Value>>);

impl FramePublisher for ProjectEvents {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let [frame] = frames.as_slice() else {
            panic!("expected one project event frame");
        };
        let event = serde_json::from_str(frame).unwrap();
        assert_eq!(filter, &event);
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct Checkouts {
    family: ProjectsFamily,
    pool: Arc<Pool>,
    directory: tempfile::TempDir,
    events: Arc<ProjectEvents>,
    _home: Fixture,
    _db: RunDatabase,
}

impl Checkouts {
    async fn new() -> Option<Self> {
        let (db, pool) = database().await?;
        let home = Fixture::new();
        let events = Arc::new(ProjectEvents::default());
        let family = home
            .start_with_publisher(
                None,
                configured_limits(),
                Some(Arc::clone(&pool)),
                events.clone(),
            )
            .await;
        Some(Self {
            family,
            pool,
            directory: tempfile::tempdir().unwrap(),
            events,
            _home: home,
            _db: db,
        })
    }

    fn events(&self) -> Vec<Value> {
        std::mem::take(&mut *self.events.0.lock().unwrap())
    }

    fn root(&self, name: &str) -> PathBuf {
        let root = self.directory.path().canonicalize().unwrap().join(name);
        fs::create_dir_all(root.join(".gobby")).unwrap();
        fs::write(
            root.join(".gobby/project.json"),
            json!({"id": PROJECT, "name": "Fixture"}).to_string(),
        )
        .unwrap();
        root
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.post_body(path, Body::from(body.to_string())).await
    }

    async fn post_body(&self, path: &str, body: Body) -> (StatusCode, Value) {
        let mut request = request(Method::POST, path, body, Caller::BreakGlass);
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let routes: &dyn RouteFamily<()> = &self.family;
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        assert!(
            routes.route_claims().iter().any(|claim| claim.matches(
                request.method(),
                request.uri().path(),
                false
            )),
            "native Projects must claim POST {path}"
        );
        let response = routes
            .serve_claim(&(), peer, request)
            .await
            .expect_err("Projects must answer the mutation itself");
        json_response(response).await
    }

    async fn persisted_checkout(&self, project: &str) -> (String, String) {
        let row = self
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT root_path, updated_at::text FROM project_checkouts
                 WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
                &[&MACHINE, &project],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    }
}

fn checkout(root: &Path) -> Value {
    json!({"machine_id": MACHINE, "root_path": root})
}

#[tokio::test]
async fn rest_init_matches_python() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let root = fixture.root("existing-marker");
    let (status, mut body) = fixture.post(INIT, json!({"path": root})).await;
    assert_eq!(status, StatusCode::OK);
    for field in ["created_at", "updated_at"] {
        let date = body.as_object_mut().unwrap().remove(field).unwrap();
        chrono::DateTime::parse_from_rfc3339(date.as_str().unwrap()).unwrap();
    }
    assert_eq!(
        body,
        json!({
            "id": PROJECT, "name": "Fixture", "display_name": "Fixture",
            "session_count": 0, "open_task_count": 0, "last_activity_at": null,
            "checkout": checkout(&root), "approval_rules": [], "validation_detection": null,
        })
    );
    let marker: Value =
        serde_json::from_slice(&fs::read(root.join(".gobby/project.json")).unwrap()).unwrap();
    assert_eq!(marker["id"], PROJECT);
    assert_eq!(
        fixture.persisted_checkout(PROJECT).await.0,
        root.to_str().unwrap()
    );
    let events = fixture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "project_event");
    assert_eq!(events[0]["event"], "checkout_registered");
    assert_eq!(events[0]["project_id"], PROJECT);
    assert_eq!(events[0]["checkout"], checkout(&root));
}

/// Python's init runs the deterministic verification refresh, so a recognizable checkout gains
/// the commands its evidence selects and a checkout with no evidence gains none.
#[tokio::test]
async fn rest_init_writes_verification_commands_like_python() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let root = fixture.root("verified");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"verification-fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("nextest.toml"), "[profile.default]\n").unwrap();
    let (status, _) = fixture.post(INIT, json!({"path": root})).await;
    assert_eq!(status, StatusCode::OK);
    let marker: Value =
        serde_json::from_slice(&fs::read(root.join(".gobby/project.json")).unwrap()).unwrap();
    assert_eq!(marker["id"], PROJECT);
    assert_eq!(
        marker["verification"],
        json!({
            "build": "cargo build",
            "unit_tests": "cargo nextest run",
            "doc_tests": "cargo test --doc",
            "format": "cargo fmt --check",
            "lint": "cargo clippy",
        })
    );

    let bare = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("bare");
    fs::create_dir(&bare).unwrap();
    let (status, _) = fixture.post(INIT, json!({"path": bare})).await;
    assert_eq!(status, StatusCode::OK);
    let marker: Value =
        serde_json::from_slice(&fs::read(bare.join(".gobby/project.json")).unwrap()).unwrap();
    assert!(marker.get("verification").is_none(), "{marker}");
}

#[tokio::test]
async fn concurrent_rest_init_publishes_one_marker_and_checkout() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let root = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("fresh");
    fs::create_dir(&root).unwrap();
    let body = json!({"path": root});
    let (first, second) = tokio::join!(fixture.post(INIT, body.clone()), fixture.post(INIT, body));
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(first, second);
    let marker: Value =
        serde_json::from_slice(&fs::read(root.join(".gobby/project.json")).unwrap()).unwrap();
    assert_eq!(marker["id"], first.1["id"]);
    assert_eq!(marker["name"], "fresh");
    assert_eq!(first.1["checkout"], checkout(&root));
    let events = fixture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "checkout_registered");
    assert_eq!(events[0]["project_id"], marker["id"]);
}

#[tokio::test]
async fn register_is_idempotent() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let root = fixture.root("register");
    let path = format!("/api/projects/{PROJECT}/checkouts");
    let body = json!({"root_path": root});
    let response = json!({"checkout": checkout(&root)});
    assert_eq!(
        fixture.post(&path, body.clone()).await,
        (StatusCode::CREATED, response.clone())
    );
    let original = fixture.persisted_checkout(PROJECT).await;
    assert_eq!(fixture.post(&path, body).await, (StatusCode::OK, response));
    assert_eq!(fixture.persisted_checkout(PROJECT).await, original);
    let events = fixture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "checkout_registered");
    assert_eq!(events[0]["checkout"], checkout(&root));
}

#[tokio::test]
async fn rebind_preserves_guards_and_resets_index() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let old = fixture.root("old");
    let new = fixture.root("new");
    let connection = fixture.pool.get().await.unwrap();
    connection
        .execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
            &[&PROJECT],
        )
        .await
        .unwrap();
    for table in ["project_checkouts", "code_indexed_project_states"] {
        connection
            .execute(
                &format!(
                    "INSERT INTO {table} (machine_id, project_id, root_path)
                     VALUES ($1::text::uuid, $2::text::uuid, $3)"
                ),
                &[&MACHINE, &PROJECT, &old.to_str().unwrap()],
            )
            .await
            .unwrap();
    }
    drop(connection);

    let path = format!("/api/projects/{PROJECT}/checkouts");
    let body = json!({"root_path": new});
    let original = fixture.persisted_checkout(PROJECT).await;
    assert_eq!(
        fixture
            .post(&format!("{path}/{FOREIGN}/rebind"), body.clone())
            .await,
        (
            StatusCode::CONFLICT,
            json!({"detail": {
                "error": "MachineOwnershipMismatchError",
                "message": format!("Project_checkout {PROJECT} belongs to machine {FOREIGN}, not current machine {MACHINE}"),
            }})
        )
    );
    assert_eq!(fixture.persisted_checkout(PROJECT).await, original);
    assert!(fixture.events().is_empty());

    assert_eq!(
        fixture
            .post(&format!("{path}/{MACHINE}/rebind"), body)
            .await,
        (StatusCode::OK, json!({"checkout": checkout(&new)}))
    );
    assert_eq!(
        fixture.persisted_checkout(PROJECT).await.0,
        new.to_str().unwrap()
    );
    let indexed = fixture
        .pool
        .get()
        .await
        .unwrap()
        .query_opt(
            "SELECT root_path FROM code_indexed_project_states
             WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
            &[&MACHINE, &PROJECT],
        )
        .await
        .unwrap();
    assert!(indexed.is_none(), "rebind must clear the old index state");
    let events = fixture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "checkout_rebound");
    assert_eq!(events[0]["checkout"], checkout(&new));
}

#[tokio::test]
async fn compare_verifies_checkout_mutations_without_replaying() {
    let fixture = Checkouts::new().await.expect("isolated test hub required");
    let original = fixture.root("compare-original");
    let moved = fixture.root("compare-moved");
    let register = format!("/api/projects/{PROJECT}/checkouts");
    let rebind = format!("{register}/{MACHINE}/rebind");
    let routes: &dyn RouteFamily<()> = &fixture.family;

    for (path, payload, expected_status, root) in [
        (
            register.as_str(),
            json!({"root_path": original}),
            StatusCode::CREATED,
            &original,
        ),
        (INIT, json!({"path": original}), StatusCode::OK, &original),
        (
            rebind.as_str(),
            json!({"root_path": moved}),
            StatusCode::OK,
            &moved,
        ),
    ] {
        let (status, response) = fixture.post(path, payload.clone()).await;
        assert_eq!(status, expected_status, "POST {path}: {response}");
        assert_eq!(response["checkout"], checkout(root));

        let persisted = fixture.persisted_checkout(PROJECT).await;
        drop(fixture.events());
        let marker = root.join(".gobby/project.json");
        let marker_before = fs::read(&marker).unwrap();
        let mut request = request(Method::POST, path, Body::empty(), Caller::BreakGlass);
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let (parts, _) = request.into_parts();
        let request_bytes = serde_json::to_vec(&payload).unwrap();
        let response_bytes = serde_json::to_vec(&response).unwrap();
        let result = routes
            .check_proxied(&parts, &request_bytes, status, &response_bytes)
            .await;
        assert!(
            matches!(result, ProxiedCheck::Verified),
            "POST {path}: {result:?}"
        );

        let mut wrong = response;
        wrong["checkout"]["root_path"] = json!(fixture.directory.path().join("unregistered"));
        let wrong_bytes = serde_json::to_vec(&wrong).unwrap();
        let result = routes
            .check_proxied(&parts, &request_bytes, status, &wrong_bytes)
            .await;
        assert!(
            matches!(result, ProxiedCheck::Mismatch(_)),
            "POST {path}: {result:?}"
        );
        assert_eq!(fixture.persisted_checkout(PROJECT).await, persisted);
        assert!(
            fixture.events().is_empty(),
            "Compare published an event for POST {path}"
        );
        assert_eq!(fs::read(marker).unwrap(), marker_before);
    }
}

#[tokio::test]
async fn compare_detects_replaced_init_marker_id_without_replaying() {
    let fixture = Checkouts::new().await.expect("isolated test hub required");
    let root = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("fresh");
    fs::create_dir(&root).unwrap();
    let body = json!({"path": root});
    let (status, answer) = fixture.post(INIT, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "fresh init: {answer}");
    let project = answer["id"].as_str().unwrap();
    assert_eq!(answer["checkout"], checkout(&root));
    let checkout_before = fixture.persisted_checkout(project).await;
    assert_eq!(checkout_before.0, root.to_str().unwrap());
    assert_eq!(fixture.events().len(), 1);

    let path = root.join(".gobby/project.json");
    let original = fs::read(&path).unwrap();
    let mut marker: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(marker["id"], project);

    let mut request = request(Method::POST, INIT, Body::empty(), Caller::BreakGlass);
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    let (parts, _) = request.into_parts();
    let request_bytes = serde_json::to_vec(&body).unwrap();
    let response_bytes = serde_json::to_vec(&answer).unwrap();
    let routes: &dyn RouteFamily<()> = &fixture.family;
    let result = routes
        .check_proxied(&parts, &request_bytes, status, &response_bytes)
        .await;
    assert!(
        matches!(result, ProxiedCheck::Verified),
        "fresh init: {result:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), original);

    assert_ne!(project, FOREIGN);
    marker["id"] = json!(FOREIGN);
    let replaced = serde_json::to_vec(&marker).unwrap();
    fs::write(&path, &replaced).unwrap();
    let result = routes
        .check_proxied(&parts, &request_bytes, status, &response_bytes)
        .await;
    assert_eq!(fixture.persisted_checkout(project).await, checkout_before);
    assert_eq!(fs::read(&path).unwrap(), replaced);
    assert!(fixture.events().is_empty(), "Compare replayed init");
    assert!(
        matches!(result, ProxiedCheck::Mismatch(_)),
        "changed init marker ID: {result:?}"
    );
}

#[tokio::test]
async fn foreign_checkout_service_stores_the_admitted_machine() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let connection = fixture.pool.get().await.unwrap();
    connection
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&FOREIGN, &MACHINE],
        )
        .await
        .unwrap();
    let foreign_root = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("only-on-the-node");
    let admitted_machine = Uuid::parse_str(FOREIGN).unwrap();
    let project = Uuid::parse_str(PROJECT).unwrap();
    let root = foreign_root.to_str().unwrap();
    let created = register_admitted_checkout(&fixture.pool, admitted_machine, project, root)
        .await
        .unwrap();
    assert!(created);
    assert!(
        !register_admitted_checkout(&fixture.pool, admitted_machine, project, root)
            .await
            .unwrap()
    );
    let rows = connection
        .query(
            "SELECT machine_id, root_path FROM project_checkouts WHERE project_id = $1",
            &[&project],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Uuid>(0), admitted_machine);
    assert_eq!(rows[0].get::<_, String>(1), foreign_root.to_str().unwrap());
    assert!(!foreign_root.exists());
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let family = ProjectsFamily::new();
    let routes: &dyn RouteFamily<()> = &family;
    let scope = routes.browser_scope().unwrap();
    let register = format!("/api/projects/{PROJECT}/checkouts");
    let rebind = format!("{register}/{MACHINE}/rebind");
    for path in [INIT, register.as_str(), rebind.as_str()] {
        assert_eq!(
            scope.object_scope(&Method::POST, path),
            Some(ObjectScope::Refuse),
            "the front door must refuse POST {path} before invoking Projects"
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let body_polls = Arc::clone(&polls);
        let body = Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(b"{}"))
        }));
        let request = request(Method::POST, path, body, confined_caller());
        let response = gobby_projects::projects::serve(None, request)
            .await
            .expect_err(
                "the native handler must refuse the confined POST before accessing services",
            );

        assert_eq!(
            json_response(*response).await,
            (
                StatusCode::FORBIDDEN,
                json!({"code": "browser_route_forbidden", "error": "Request rejected"})
            )
        );
        assert_eq!(
            polls.load(Ordering::Relaxed),
            0,
            "POST {path} polled its body"
        );
    }
}

#[tokio::test]
async fn project_mutations_bound_streamed_bodies_before_parsing() {
    let Some(fixture) = Checkouts::new().await else {
        return;
    };
    let chunk = Bytes::from(vec![b' '; 1024 * 1024]);
    for path in [
        INIT.to_owned(),
        format!("/api/projects/{PROJECT}/checkouts"),
        format!("/api/projects/{PROJECT}/checkouts/{MACHINE}/rebind"),
        "/api/projects/not-a-uuid/checkouts".to_owned(),
    ] {
        let body = Body::from_stream(stream::iter([
            Ok::<_, Infallible>(chunk.clone()),
            Ok(chunk.clone()),
            Ok(Bytes::from_static(b" ")),
        ]));
        assert_eq!(
            fixture.post_body(&path, body).await,
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"detail": "Project mutation body exceeds wire limit"}),
            ),
            "POST {path} must reject the cumulative body without Content-Length"
        );
    }
    assert!(fixture.events().is_empty());
}
