//! Python project read shapes and object scope at the Projects family boundary.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_projects::ProjectsFamily;
use serde_json::{Value, json};

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const OTHER: &str = "49210000-0000-4000-8000-000000000001";
const DELETED: &str = "49210000-0000-4000-8000-000000000002";
const REMOTE: &str = "49210000-0000-4000-8000-000000000003";
const ABSENT: &str = "49210000-0000-4000-8000-000000000004";
const NON_OWNER: &str = "49210000-0000-4000-8000-000000000009";
const NON_OWNER_MACHINE: &str = "49210000-0000-4000-8000-00000000000a";
const STAMP: &str = "2026-01-02T03:04:05+00:00";
const STAMP_Z: &str = "2026-01-02T03:04:05Z";
const PROJECTS: &str = "/api/projects";
const FILE_PROJECTS: &str = "/api/files/projects";

struct Inventory {
    routes: ProjectsFamily,
    local: PathBuf,
    remote: PathBuf,
    _checkout_root: tempfile::TempDir,
    _family_home: Fixture,
}

impl Inventory {
    async fn seed(pool: Arc<Pool>) -> Self {
        let home = Fixture::new();
        let checkout_root = tempfile::tempdir().unwrap();
        let local = checkout_root.path().join("local");
        let remote = checkout_root.path().join("remote");
        fs::create_dir_all(local.join(".gobby")).unwrap();
        fs::create_dir_all(remote.join(".gobby")).unwrap();
        fs::write(
            local.join(".gobby/project.json"),
            br#"{"tool_approvals":{"allow":["mcp__fixture__local"]}}"#,
        )
        .unwrap();
        fs::write(
            remote.join(".gobby/project.json"),
            br#"{"tool_approvals":{"allow":["mcp__fixture__remote"]}}"#,
        )
        .unwrap();
        let db = pool.get().await.unwrap();
        db.batch_execute(&format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{REMOTE}', '{MACHINE}');
             INSERT INTO users (id, email, name, password_hash) VALUES
                ('{NON_OWNER}', 'inventory-non-owner@example.test', 'Non-owner', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{NON_OWNER_MACHINE}', '{NON_OWNER}');
             INSERT INTO projects (id, name, deleted_at) VALUES
                ('{OTHER}', 'Other', NULL), ('{DELETED}', 'Archived', now());
             UPDATE projects SET created_at = '{STAMP}', updated_at = '{STAMP}';
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, updated_at) VALUES
                ('49210000-0000-4000-8000-000000000005', 'inventory-live', '{MACHINE}', 'codex', '{PROJECT}', 'active', '{STAMP}'),
                ('49210000-0000-4000-8000-000000000006', 'inventory-ended', '{MACHINE}', 'codex', '{PROJECT}', 'completed', '{STAMP}');
             INSERT INTO tasks (id, project_id, title, closed_at, closed_reason) VALUES
                ('49210000-0000-4000-8000-000000000007', '{PROJECT}', 'Open', NULL, NULL),
                ('49210000-0000-4000-8000-000000000008', '{PROJECT}', 'Closed', '{STAMP}', 'fixture');"
        ))
        .await
        .unwrap();
        db.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
             ($1::text::uuid, $2::text::uuid, $3), ($4::text::uuid, $5::text::uuid, $6)",
            &[
                &MACHINE,
                &PROJECT,
                &local.to_str().unwrap(),
                &REMOTE,
                &OTHER,
                &remote.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();
        drop(db);
        let routes = home.start(None, configured_limits(), Some(pool)).await;
        Self {
            routes,
            local,
            remote,
            _checkout_root: checkout_root,
            _family_home: home,
        }
    }

    async fn get(&self, path: &str, caller: Caller) -> (StatusCode, Value) {
        let routes: &dyn RouteFamily<()> = &self.routes;
        let request = request(Method::GET, path, Body::empty(), caller);
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        let claim = routes
            .route_claims()
            .iter()
            .any(|claim| claim.matches(request.method(), request.uri().path(), false));
        assert!(claim, "native Projects must claim {path}");
        let response = routes
            .serve_claim(&(), peer, request)
            .await
            .expect_err("Projects must answer its claimed route");
        json_response(response).await
    }

    fn local_project(&self, last_activity: &str) -> Value {
        let mut row = project(PROJECT, "Fixture", checkout(MACHINE, &self.local));
        row["approval_rules"] = json!(["mcp__fixture__local"]);
        row["session_count"] = json!(1);
        row["open_task_count"] = json!(1);
        row["last_activity_at"] = json!(last_activity);
        row
    }

    fn all(&self, last_activity: &str) -> Value {
        json!([
            self.local_project(last_activity),
            project(OTHER, "Other", Value::Null),
            project(PERSONAL, "_personal", Value::Null),
        ])
    }
}

fn checkout(machine: &str, root: &Path) -> Value {
    json!({"machine_id": machine, "root_path": root})
}

fn project(id: &str, name: &str, checkout: Value) -> Value {
    let display_name = if name == "_personal" {
        "Personal"
    } else {
        name
    };
    json!({
        "id": id, "name": name, "display_name": display_name,
        "created_at": STAMP, "updated_at": STAMP, "session_count": 0,
        "open_task_count": 0, "last_activity_at": null, "checkout": checkout,
        "approval_rules": [], "validation_detection": null,
    })
}

#[tokio::test]
async fn list_matches_python() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    assert_eq!(
        inventory.get(PROJECTS, Caller::BreakGlass).await,
        (StatusCode::OK, inventory.all(STAMP))
    );
}

#[tokio::test]
async fn list_includes_deleted_projects_only_on_request() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    let requested = format!("{PROJECTS}?include_deleted=true");
    let (status, mut body) = inventory.get(&requested, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::OK);
    let deleted_at = body[0]
        .as_object_mut()
        .expect("deleted project row")
        .remove("deleted_at");
    assert!(
        deleted_at.is_some_and(|stamp| stamp.is_string()),
        "the first row is deleted"
    );
    let mut expected = vec![project(DELETED, "Archived", Value::Null)];
    expected.extend(inventory.all(STAMP).as_array().unwrap().iter().cloned());
    assert_eq!(body, Value::Array(expected));

    let declined = format!("{PROJECTS}?include_deleted=false");
    assert_eq!(
        inventory.get(&declined, Caller::BreakGlass).await,
        (StatusCode::OK, inventory.all(STAMP))
    );
    assert_eq!(
        inventory.get(&requested, confined_caller()).await,
        (StatusCode::OK, json!([inventory.local_project(STAMP)])),
        "a confined caller still sees only its own project"
    );
}

#[tokio::test]
async fn detail_matches_python() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    assert_eq!(
        inventory
            .get(&format!("{PROJECTS}/{PROJECT}"), Caller::BreakGlass)
            .await,
        (StatusCode::OK, inventory.local_project(STAMP_Z))
    );
}

#[tokio::test]
async fn checkout_matches_python() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    for (id, row) in [
        (PROJECT, checkout(MACHINE, &inventory.local)),
        (OTHER, Value::Null),
    ] {
        assert_eq!(
            inventory
                .get(&format!("{PROJECTS}/{id}/checkouts"), Caller::BreakGlass)
                .await,
            (StatusCode::OK, json!({"checkout": row}))
        );
    }
}

#[tokio::test]
async fn file_inventory_matches_python() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    assert_eq!(
        inventory.get(FILE_PROJECTS, Caller::BreakGlass).await,
        (StatusCode::OK, inventory.all(STAMP_Z))
    );
}

#[tokio::test]
async fn machine_scope_blocks_foreign_filesystem_access() {
    let owner = Caller::ApiKey {
        user_id: MACHINE.into(),
        machine_id: MACHINE.into(),
        key_id: "fixture-owner".into(),
    };
    let non_owner = Caller::ApiKey {
        user_id: NON_OWNER.into(),
        machine_id: NON_OWNER_MACHINE.into(),
        key_id: "fixture-non-owner".into(),
    };
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    assert_eq!(
        inventory
            .get(&format!("{PROJECTS}?machine_id={REMOTE}"), owner.clone())
            .await,
        (
            StatusCode::OK,
            json!([project(OTHER, "Other", checkout(REMOTE, &inventory.remote))])
        )
    );
    assert_eq!(
        inventory
            .get(&format!("{PROJECTS}?machine_id={ABSENT}"), owner)
            .await,
        (
            StatusCode::FORBIDDEN,
            json!({"success": false, "error": "machine_not_found", "error_code": "machine_not_found", "stage": "none"})
        )
    );
    assert_eq!(
        inventory
            .get(&format!("{PROJECTS}?machine_id={REMOTE}"), non_owner)
            .await,
        (
            StatusCode::FORBIDDEN,
            json!({"success": false, "error": "machine_not_owned", "error_code": "machine_not_owned", "stage": "none"})
        )
    );
    assert_eq!(
        inventory
            .get(
                &format!("{PROJECTS}?machine_id={ABSENT}"),
                Caller::BreakGlass
            )
            .await,
        (StatusCode::OK, json!([]))
    );
}

#[tokio::test]
async fn confined_project_lists_filter_by_owner() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    for (route, last_activity) in [(PROJECTS, STAMP), (FILE_PROJECTS, STAMP_Z)] {
        assert_eq!(
            inventory.get(route, confined_caller()).await,
            (
                StatusCode::OK,
                json!([inventory.local_project(last_activity)])
            )
        );
    }
}

#[tokio::test]
async fn confined_project_objects_404_for_foreign_project() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    for suffix in ["", "/checkouts"] {
        assert_eq!(
            inventory
                .get(&format!("{PROJECTS}/{OTHER}{suffix}"), confined_caller())
                .await,
            (
                StatusCode::NOT_FOUND,
                json!({"detail": "Project not found"})
            )
        );
    }
    let mut caller = confined_caller();
    if let Caller::BrowserConfined(ref mut context) = caller {
        context.project_id = OTHER.into();
    }
    assert_eq!(
        inventory
            .get(&format!("{PROJECTS}/{OTHER}/checkouts"), caller)
            .await,
        (StatusCode::OK, json!({"checkout": null}))
    );
}

/// An agent acts for the owner of its machine. A machine nobody owns gives it no user.
#[tokio::test]
async fn an_agent_reads_only_its_machine_owners_machines() {
    let Some((_db, inventory)) = fixture().await else {
        return;
    };
    let agent = |machine: &str| {
        Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: "49210000-0000-4000-8000-000000000005".into(),
            project_id: PROJECT.into(),
            machine_id: machine.into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        })
    };
    let remote = format!("{PROJECTS}?machine_id={REMOTE}");
    assert_eq!(
        inventory.get(&remote, agent(MACHINE)).await,
        (
            StatusCode::OK,
            json!([project(OTHER, "Other", checkout(REMOTE, &inventory.remote))])
        )
    );
    // A request that names no machine asks for this one.
    for (path, machine) in [
        (remote.as_str(), NON_OWNER_MACHINE),
        (PROJECTS, NON_OWNER_MACHINE),
        (PROJECTS, ABSENT),
    ] {
        assert_eq!(
            inventory.get(path, agent(machine)).await,
            (
                StatusCode::FORBIDDEN,
                json!({"success": false, "error": "machine_not_owned", "error_code": "machine_not_owned", "stage": "none"})
            ),
            "{path} from {machine}"
        );
    }
}

#[tokio::test]
async fn a_deleted_personal_project_leads_the_file_inventory_only() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    let inventory = Inventory::seed(pool.clone()).await;
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "UPDATE projects SET deleted_at = '{STAMP}', updated_at = '{STAMP}' WHERE id = '{PERSONAL}'"
        ))
        .await
        .unwrap();
    let other = project(OTHER, "Other", Value::Null);
    let mut personal = project(PERSONAL, "_personal", Value::Null);
    personal["deleted_at"] = json!(STAMP);
    assert_eq!(
        inventory.get(FILE_PROJECTS, Caller::BreakGlass).await,
        (
            StatusCode::OK,
            json!([personal, inventory.local_project(STAMP_Z), other])
        )
    );
    assert_eq!(
        inventory.get(PROJECTS, Caller::BreakGlass).await,
        (
            StatusCode::OK,
            json!([inventory.local_project(STAMP), other])
        )
    );
}

async fn fixture() -> Option<(gobby_test_support::database::RunDatabase, Inventory)> {
    let (db, pool) = database().await?;
    let inventory = Inventory::seed(pool).await;
    Some((db, inventory))
}
