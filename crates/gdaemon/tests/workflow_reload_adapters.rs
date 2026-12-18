use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::{FrontDoorState, auth::AuthState, health::BackendState};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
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
    service: WorkflowReload,
    client: Client,
    unregistered: TempDir,
    checkout: TempDir,
    home: TempDir,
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
        write_pipeline(
            &checkout.path().join(".gobby/workflows"),
            "registered-pipeline",
        );
        write_pipeline(
            &unregistered.path().join(".gobby/workflows"),
            "unregistered-pipeline",
        );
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
        let registry =
            ToolRegistry::new(vec![Box::new(service.clone())]).expect("register reload tool");
        Some(Self {
            registry,
            service,
            client,
            unregistered,
            checkout,
            home,
            _database: database,
        })
    }

    async fn reload(&self, caller: ToolCaller, dispatch_project: Uuid, args: Value) -> Value {
        self.registry
            .call(
                SERVER,
                TOOL,
                ToolContext {
                    caller: Some(caller),
                    project_id: Some(dispatch_project.to_string()),
                    ..ToolContext::default()
                },
                args,
            )
            .await
            .expect("call reload through the registry")
    }

    fn http_state(&self) -> FrontDoorState {
        let auth = AuthState::new("fixture-backend".into(), None, Default::default())
            .expect("fixture auth");
        let mut state = FrontDoorState::new(
            "127.0.0.1:9".parse().unwrap(),
            BackendState::Down,
            Arc::new(auth),
        );
        let mut extensions = Extensions::new();
        extensions.insert(self.service.clone());
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: state.context.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: self.home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        state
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

fn http_family() -> &'static dyn RouteFamily<FrontDoorState> {
    *FAMILIES
        .iter()
        .find(|family| family.name() == "pipelines")
        .expect("pipelines route family")
}

fn api_key() -> ToolCaller {
    ToolCaller::ApiKey {
        user_id: USER.to_string(),
    }
}

fn write_pipeline(workflows: &Path, name: &str) {
    let directory = workflows.join("pipelines");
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
    let family = http_family();
    assert!(family.claims(&parts));
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
}

#[tokio::test]
async fn mcp_reload_ignores_raw_paths_and_uses_the_registered_project_checkout() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let result = fixture
        .reload(
            api_key(),
            MACHINE,
            json!({"project_id": PROJECT, "project_path": fixture.unregistered.path()}),
        )
        .await;
    assert_eq!(
        BackendTable::compiled_default(&fixture.registry).backend(SERVER, TOOL),
        Backend::Proxy
    );
    assert_eq!(result["success"], true);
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
        .reload(
            ToolCaller::Agent {
                session_id: "synthetic-session".into(),
                project_id: PROJECT.to_string(),
                user_id: Some("synthetic-user".into()),
                agent_run_id: None,
            },
            PROJECT,
            json!({"project_id": PROJECT, "project_path": fixture.unregistered.path()}),
        )
        .await;
    assert_eq!(result["error_code"], "forbidden");
    assert_eq!(result["success"], false);
    assert!(fixture.project_pipelines().await.is_empty());
}

#[tokio::test]
async fn mcp_reload_refuses_path_without_id_and_mismatched_scope() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    for (caller, args, expected) in [
        (
            api_key(),
            json!({"project_path": fixture.unregistered.path()}),
            "project_id is required with project_path",
        ),
        (
            ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            },
            json!({"project_id": MACHINE}),
            "Project scope mismatch",
        ),
    ] {
        let result = fixture.reload(caller, PROJECT, args).await;
        assert_eq!(result["error_code"], "invalid_arguments");
        assert_eq!(result["error"], expected);
    }
    assert!(fixture.project_pipelines().await.is_empty());
}

#[tokio::test]
async fn mcp_reload_refuses_a_bound_launcher_before_project_or_global_writes() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    write_pipeline(&fixture.home.path().join("workflows"), "fixture-global");
    let before = global_definitions(&fixture.client).await;
    let result = fixture
        .reload(
            ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(Some(USER.to_string())),
            },
            PROJECT,
            json!({"project_id": PROJECT}),
        )
        .await;
    assert_eq!(result["error_code"], "forbidden");
    assert_eq!(result["success"], false);
    assert!(fixture.project_pipelines().await.is_empty());
    assert_eq!(global_definitions(&fixture.client).await, before);
}

async fn global_definitions(client: &Client) -> Value {
    client
        .query_one(
            "SELECT jsonb_build_array(
                (SELECT jsonb_agg(to_jsonb(a) ORDER BY id) FROM agent_definitions a WHERE project_id IS NULL),
                (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM rule_definitions r WHERE project_id IS NULL),
                (SELECT jsonb_agg(to_jsonb(p) ORDER BY id) FROM pipeline_definitions p WHERE project_id IS NULL),
                (SELECT jsonb_agg(to_jsonb(v) ORDER BY id) FROM session_variable_defaults v WHERE project_id IS NULL),
                (SELECT jsonb_agg(to_jsonb(d) ORDER BY provider_id) FROM detection_manifests d)
            )",
            &[],
        )
        .await
        .expect("read global definitions")
        .get(0)
}

#[tokio::test]
async fn http_reload_wraps_delivery_disposition_failure() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let definition = json!({
        "when": "not variables.get('sample_seen')",
        "effects": [
            {"type": "inject_context", "content": "sample"},
            {"type": "set_variable", "variable": "sample_seen", "value": true, "when": "true"},
        ],
    });
    fixture
        .client
        .execute(
            "INSERT INTO rule_definitions (id, name, definition_json, source)
         VALUES ($1, 'fixture-delivery-rule', $2, 'custom')",
            &[&Uuid::new_v4(), &definition],
        )
        .await
        .expect("seed an ambiguous legacy delivery rule");

    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{PATH}?project_id={PROJECT}"))
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "fixture-key".into(),
        }))
        .body(Body::empty())
        .unwrap();
    let response = http_family()
        .serve_claim(
            &fixture.http_state(),
            "127.0.0.1:9".parse().unwrap(),
            request,
        )
        .await
        .expect_err("native claim should answer");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["status"], "success");
    assert_eq!(result["message"], "Workflow cache reloaded");
    assert!(result["response_time_ms"].as_f64().is_some());
    assert_eq!(result["details"]["imported_workflows_synced"], 1);
    assert_eq!(result["details"]["success"], false);
    assert!(
        result["details"]["error"]
            .as_str()
            .unwrap()
            .starts_with("delivery disposition:")
    );
    assert!(
        result["details"]
            .get("detection_manifests_reloaded")
            .is_none()
    );
}

/// Replays the captured Python outcome in
/// tests/contracts/v3/catalog_tpl_mcp_reload_cache_rule_refused.json: a grouped rule file
/// whose condition calls a function outside its event's contract keeps the valid sibling,
/// skips the refused rule and reports the file as one import error.
#[tokio::test]
async fn mcp_reload_skips_a_refused_grouped_rule_and_keeps_its_sibling() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let rules = fixture.checkout.path().join(".gobby/workflows/rules");
    std::fs::create_dir_all(&rules).expect("rule directory");
    std::fs::write(
        rules.join("mixed.yaml"),
        "group: fixture-group\nrules:\n  fixture-refused:\n    event: task_close\n    when: \"fixture_missing()\"\n    effects:\n      - type: block\n        reason: fixture\n  fixture-sibling:\n    event: task_close\n    when: \"False\"\n    effects:\n      - type: block\n        reason: fixture\n",
    )
    .expect("grouped rule file");

    let result = fixture
        .reload(api_key(), MACHINE, json!({"project_id": PROJECT}))
        .await;

    assert_eq!(result["success"], true);
    assert_eq!(result["imported_workflows_synced"], 1);
    assert_eq!(result["imported_workflows_retired"], 0);
    let errors = result["imported_workflow_sync_errors"].as_array();
    assert_eq!(errors.map(Vec::len), Some(1));
    assert!(errors.unwrap()[0].as_str().unwrap().contains("mixed.yaml"));
    let rules: Value = fixture
        .client
        .query_one(
            "SELECT COALESCE(jsonb_agg(jsonb_build_array(name, tags) ORDER BY name), '[]')
             FROM rule_definitions WHERE project_id = $1 AND deleted_at IS NULL",
            &[&PROJECT],
        )
        .await
        .expect("read project rules")
        .get(0);
    assert_eq!(
        rules,
        json!([["fixture-sibling", ["user", "project-workflow-import"]]])
    );
}
