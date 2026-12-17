use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, Request};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::serve::native_reload::WorkflowReload;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::fixture_database;

const MACHINE: Uuid = Uuid::from_u128(0x7082_0000_0000_4000_8000_0000_0000_0001);
const PROJECT: Uuid = Uuid::from_u128(0x7082_0000_0000_4000_8000_0000_0000_0002);
const USER: Uuid = Uuid::from_u128(0x7082_0000_0000_4000_8000_0000_0000_0003);
const SERVER: &str = "gobby-workflows";
const TOOL: &str = "reload_cache";
const PATH: &str = "/api/admin/workflows/reload";

struct Fixture {
    registry: ToolRegistry,
    client: Client,
    unregistered: TempDir,
    _checkout: TempDir,
    _home: TempDir,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> Option<Self> {
        let database = fixture_database::ready_database()?;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect the fixture database");
        tokio::spawn(connection);
        let checkout = tempfile::tempdir().expect("registered checkout");
        let unregistered = tempfile::tempdir().expect("unregistered checkout");
        let home = tempfile::tempdir().expect("daemon home");
        write_pipeline(checkout.path(), "registered-pipeline");
        write_pipeline(unregistered.path(), "unregistered-pipeline");
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'reload@example.test', 'Synthetic', 'synthetic')",
                &[&USER],
            )
            .await
            .expect("seed the fixture machine owner");
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'reload-machine', $2)",
                &[&MACHINE, &USER],
            )
            .await
            .expect("seed the registered checkout's machine");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'reload fixture')",
                &[&PROJECT],
            )
            .await
            .expect("seed a project");
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
                &[&MACHINE, &PROJECT, &checkout.path().to_str().expect("checkout path")],
            )
            .await
            .expect("register the local checkout");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-workflow-reload-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        let service = WorkflowReload::new(Arc::new(pool), home.path().to_owned(), MACHINE);
        let registry = ToolRegistry::new(vec![Box::new(service)]).expect("register reload tool");
        Some(Self {
            registry,
            client,
            unregistered,
            _checkout: checkout,
            _home: home,
            _database: database,
        })
    }

    async fn reload(&self, caller: ToolCaller) -> Value {
        self.registry
            .call(
                SERVER,
                TOOL,
                ToolContext {
                    caller: Some(caller),
                    project_id: Some(PROJECT.to_string()),
                    ..ToolContext::default()
                },
                json!({"project_id": PROJECT, "project_path": self.unregistered.path()}),
            )
            .await
            .expect("call reload through the registry")
    }

    async fn project_pipelines(&self) -> Vec<String> {
        self.client
            .query(
                "SELECT name FROM pipeline_definitions WHERE project_id = $1 AND deleted_at IS NULL ORDER BY name",
                &[&PROJECT],
            )
            .await
            .expect("read scoped definitions")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }
}

fn write_pipeline(root: &Path, name: &str) {
    let directory = root.join(".gobby/workflows/pipelines");
    std::fs::create_dir_all(&directory).expect("pipeline directory");
    std::fs::write(
        directory.join("fixture.yaml"),
        format!("type: pipeline\nname: {name}\nsteps:\n  - id: sample\n    exec: echo sample\n"),
    )
    .expect("synthetic pipeline");
}

#[test]
fn http_reload_claim_defaults_to_python() {
    let (parts, _) = Request::builder()
        .method(Method::POST)
        .uri(PATH)
        .body(())
        .unwrap()
        .into_parts();
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == "pipelines")
        .expect("pipelines route family");
    assert!(family.claims(&parts));
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
}

#[tokio::test]
async fn mcp_reload_ignores_raw_paths_and_uses_the_registered_project_checkout() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let result = fixture
        .reload(ToolCaller::ApiKey {
            user_id: "synthetic-user".into(),
        })
        .await;
    assert_eq!(result["imported_workflows_synced"], 1);
    assert_eq!(result["imported_workflows_retired"], 0);
    assert_eq!(fixture.project_pipelines().await, ["registered-pipeline"]);
}

#[tokio::test]
async fn mcp_reload_refuses_agents_before_importing() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let result = fixture
        .reload(ToolCaller::Agent {
            session_id: "synthetic-session".into(),
            project_id: PROJECT.to_string(),
            user_id: Some("synthetic-user".into()),
            agent_run_id: None,
        })
        .await;
    assert_eq!(result["error_code"], "forbidden");
    assert_eq!(result["success"], false);
    assert!(fixture.project_pipelines().await.is_empty());
}
