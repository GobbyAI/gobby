//! Ordinary checkout mutations through the Projects route family.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use gobby_core::admission::{Caller, ObjectScope};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_projects::ProjectsFamily;
use gobby_projects::projects::cwd_marker_checkout::{CheckoutInsert, RegistrationStore};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, database, json_response, request,
};

const INIT: &str = "/api/projects/init";
const FOREIGN: &str = "21000000-0000-4000-8000-0000000000f9";

struct Checkouts {
    family: ProjectsFamily,
    pool: Arc<Pool>,
    directory: tempfile::TempDir,
    _home: Fixture,
    _db: RunDatabase,
}

impl Checkouts {
    async fn new() -> Option<Self> {
        let (db, pool) = database().await?;
        let home = Fixture::new();
        let family = home
            .start(None, configured_limits(), Some(Arc::clone(&pool)))
            .await;
        Some(Self {
            family,
            pool,
            directory: tempfile::tempdir().unwrap(),
            _home: home,
            _db: db,
        })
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
        let mut request = request(
            Method::POST,
            path,
            Body::from(body.to_string()),
            Caller::BreakGlass,
        );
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

    async fn persisted_checkout(&self) -> (String, String) {
        let row = self
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT root_path, updated_at::text FROM project_checkouts
                 WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
                &[&MACHINE, &PROJECT],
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
    assert_eq!(fixture.persisted_checkout().await.0, root.to_str().unwrap());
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
    let original = fixture.persisted_checkout().await;
    assert_eq!(fixture.post(&path, body).await, (StatusCode::OK, response));
    assert_eq!(fixture.persisted_checkout().await, original);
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
    let original = fixture.persisted_checkout().await;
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
    assert_eq!(fixture.persisted_checkout().await, original);

    assert_eq!(
        fixture
            .post(&format!("{path}/{MACHINE}/rebind"), body)
            .await,
        (StatusCode::OK, json!({"checkout": checkout(&new)}))
    );
    assert_eq!(fixture.persisted_checkout().await.0, new.to_str().unwrap());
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
    let result = fixture
        .pool
        .register(admitted_machine, project, &foreign_root)
        .await
        .unwrap();
    assert!(matches!(result, CheckoutInsert::Registered));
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

#[test]
fn confined_non_get_refuses_before_mutation() {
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
    }
}
