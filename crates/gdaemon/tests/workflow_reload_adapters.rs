use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::{COOKIE, HOST};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState, auth::AuthState, health::BackendState};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_daemon::serve::native_reload::WorkflowReload;
use gobby_pipelines::reload::{apply_reload, plan_reload, registered_checkouts};
use gobby_pipelines::store::PipelineStore;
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
const DEFINITIONS: &str = "/api/pipelines/definitions";
const DEFINITION_TOOLS: [&str; 6] = [
    "create_pipeline",
    "delete_pipeline",
    "export_pipeline",
    "get_pipeline",
    "list_pipelines",
    "update_pipeline",
];

struct Fixture {
    registry: ToolRegistry,
    service: WorkflowReload,
    pool: Arc<Pool>,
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
        let pool = Arc::new(pool);
        let service = WorkflowReload::new(Arc::clone(&pool), home.path().to_owned(), MACHINE);
        let registry =
            ToolRegistry::new(vec![Box::new(service.clone())]).expect("register reload tool");
        Some(Self {
            registry,
            service,
            pool,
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
        extensions.insert(gobby_daemon::serve::native_reload::pipeline_definitions(
            Arc::clone(&self.pool),
            Default::default(),
        ));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: state.context.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&self.pool)),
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

#[test]
fn pipelines_family_claims_definitions_and_executions_with_proxy_default() {
    let family = http_family();
    for (method, suffix) in [
        (Method::GET, ""),
        (Method::POST, ""),
        (Method::GET, "/templates"),
        (Method::POST, "/import"),
        (Method::GET, "/id"),
        (Method::PUT, "/id"),
        (Method::DELETE, "/id"),
        (Method::PUT, "/id/toggle"),
        (Method::POST, "/id/restore"),
        (Method::GET, "/id/export"),
        (Method::POST, "/id/duplicate"),
        (Method::POST, "/id/move-to-project"),
        (Method::POST, "/id/move-to-global"),
        (Method::POST, "/id/restore-from-template"),
    ] {
        let (parts, _) = Request::builder()
            .method(method)
            .uri(format!("{DEFINITIONS}{suffix}"))
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            family.claims(&parts),
            "{} {} is unclaimed",
            parts.method,
            parts.uri
        );
    }
    for (method, path) in [
        (Method::POST, "/api/pipelines/run"),
        (Method::GET, "/api/pipelines/executions"),
        (Method::GET, "/api/pipelines/executions/search"),
        (Method::GET, "/api/pipelines/execution-id"),
        (Method::POST, "/api/pipelines/approve/token"),
        (Method::POST, "/api/pipelines/reject/token"),
    ] {
        let (parts, _) = Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            family.claims(&parts),
            "{} {} is unclaimed",
            parts.method,
            parts.uri
        );
    }
    for (method, path) in [
        (Method::GET, "/api/pipelines/run/extra"),
        (Method::PATCH, "/api/pipelines/definitions/id"),
        (Method::POST, "/api/pipelines/definitions/id/unknown"),
        (Method::GET, "/api/admin/workflows/reload"),
    ] {
        let (parts, _) = Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            !family.claims(&parts),
            "{} {} was captured",
            parts.method,
            parts.uri
        );
    }
    assert!(family.browser_scope().is_some());
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
}

struct LiveBrowser;

impl CapabilityLiveness for LiveBrowser {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

#[tokio::test]
async fn native_definition_http_dispatches_with_project_scope() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let imported = fixture
        .reload(api_key(), PROJECT, json!({"project_id": PROJECT}))
        .await;
    assert_eq!(imported["imported_workflows_synced"], 1);
    const NOW: i64 = 1_800_000_000;
    let browser = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW as f64)));
    let state = fixture.http_state().with_browser_testing(
        BrowserTestingOwner::Native,
        Arc::clone(&browser),
        Arc::new(LiveBrowser),
    );
    let defaults = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    assert!(!defaults.native_path(&state, &Method::GET, DEFINITIONS, false));
    let routes = BTreeMap::from([("pipelines".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    let door = FrontDoor::new(state, table);
    let peer = "127.0.0.1:9".parse().unwrap();
    let request = |method: Method, path: &str, project_id: Uuid| {
        let claims = AgentClaims {
            kind: "session".into(),
            project_id: project_id.to_string(),
            session_id: Uuid::from_u128(0x7082_0000_0000_4000_8000_0000_0000_0005).to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: NOW,
            exp: NOW + 3600,
        };
        let token = browser.mint(&USER.to_string(), &claims);
        Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "127.0.0.1")
            .header(COOKIE, format!("gobby_session={token}"))
            .body(Body::empty())
            .unwrap()
    };
    let response = door
        .handle(request(Method::GET, DEFINITIONS, PROJECT), peer, false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    // The reload also published bundled global definitions, visible in this scope.
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    let rows = value["definitions"].as_array().expect("definition list");
    let project = PROJECT.to_string();
    assert!(
        rows.iter()
            .all(|row| row["project_id"].is_null() || row["project_id"] == project)
    );
    let registered = rows
        .iter()
        .find(|row| row["name"] == "registered-pipeline")
        .expect("registered project pipeline");
    assert_eq!(registered["project_id"], project);
    let id = registered["id"].as_str().expect("definition id");
    let object = format!("{DEFINITIONS}/{id}");
    let foreign = Uuid::from_u128(0x7082_0000_0000_4000_8000_0000_0000_0004);
    let response = door
        .handle(request(Method::GET, &object, foreign), peer, false)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    for (method, path) in [
        (Method::POST, DEFINITIONS),
        (Method::PUT, &object),
        (Method::DELETE, &object),
    ] {
        let response = door
            .handle(request(method, path, PROJECT), peer, false)
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn production_registry_binds_definition_tools_without_activating_them() {
    use gobby_daemon::lifecycle::worker_ops::WorkerOps;

    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let mut services = Extensions::new();
    services.insert(fixture.service.clone());
    let registry = production_registry(&mut ServeDeps {
        pool: Arc::clone(&fixture.pool),
        services: &mut services,
        composer_release: None,
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    })
    .expect("production MCP registry");
    let backends = BackendTable::compiled_default(&registry);
    for name in DEFINITION_TOOLS {
        assert!(
            registry.tool(SERVER, name).is_some(),
            "{name} missing from production"
        );
        assert_eq!(backends.backend(SERVER, name), Backend::Proxy);
    }
    assert!(registry.tool(SERVER, TOOL).is_some());
    let imported = fixture
        .reload(api_key(), PROJECT, json!({"project_id": PROJECT}))
        .await;
    assert_eq!(imported["imported_workflows_synced"], 1);
    let result = registry
        .call(
            SERVER,
            "list_pipelines",
            ToolContext {
                caller: Some(api_key()),
                project_id: Some(PROJECT.to_string()),
                ..ToolContext::default()
            },
            json!({}),
        )
        .await
        .expect("native definition call");
    let rows = result["pipelines"].as_array().expect("definition list");
    let project_names: Vec<_> = rows
        .iter()
        .filter(|row| row["is_project"] == true)
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(project_names, ["registered-pipeline"]);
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

#[tokio::test]
async fn invalid_template_preserves_the_prior_rule_and_accepts_its_group_sibling() {
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let rules = fixture.checkout.path().join(".gobby/workflows/rules");
    std::fs::create_dir_all(&rules).unwrap();
    let file = rules.join("mixed-template.yaml");
    std::fs::write(
        &file,
        r#"
group: synthetic-templates
rules:
  fixture-existing:
    event: session_start
    effects:
      - type: inject_context
        template: "original content"
"#,
    )
    .unwrap();
    let original = fixture
        .reload(api_key(), PROJECT, json!({"project_id": PROJECT}))
        .await;
    assert_eq!(original["success"], true);
    let before: Value = fixture.client.query_one(
        "SELECT definition_json FROM rule_definitions WHERE project_id = $1 AND name = 'fixture-existing' AND deleted_at IS NULL",
        &[&PROJECT],
    ).await.unwrap().get(0);

    std::fs::write(
        &file,
        r#"
group: synthetic-templates
rules:
  fixture-existing:
    event: session_start
    effects:
      - type: inject_context
        template: "{% if %}invalid content{% endif %}"
  fixture-sibling:
    event: session_start
    effects:
      - type: inject_context
        template: "sibling content"
"#,
    )
    .unwrap();
    let result = fixture
        .reload(api_key(), PROJECT, json!({"project_id": PROJECT}))
        .await;
    assert_eq!(result["success"], true);
    assert_eq!(result["imported_workflows_synced"], 1);
    assert_eq!(result["imported_workflows_retired"], 0);
    assert_eq!(
        result["imported_workflow_sync_errors"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let rows = fixture.client.query(
        "SELECT name, definition_json FROM rule_definitions WHERE project_id = $1 AND deleted_at IS NULL ORDER BY name",
        &[&PROJECT],
    ).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, String>(0), "fixture-existing");
    assert_eq!(rows[0].get::<_, Value>(1), before);
    assert_eq!(rows[1].get::<_, String>(0), "fixture-sibling");
}

#[tokio::test]
async fn landed_import_matches_python_on_isolated_databases() {
    let Some(native) = Fixture::open().await else {
        return;
    };
    let python = Fixture::open()
        .await
        .expect("second isolated database is required");
    let checkout = native.checkout.path();
    python
        .client
        .execute(
            "UPDATE project_checkouts SET root_path = $1 WHERE machine_id = $2 AND project_id = $3",
            &[&checkout.to_str().unwrap(), &MACHINE, &PROJECT],
        )
        .await
        .unwrap();
    let home = native.home.path();
    std::fs::write(home.join("machine_id"), MACHINE.to_string()).unwrap();
    write_pipeline(&home.join("workflows"), "fixture-global");
    let checkouts = registered_checkouts(&native.pool, MACHINE, None)
        .await
        .unwrap();
    let store = PipelineStore::from_shared_pool(Arc::clone(&native.pool));

    let run_native = async || {
        let plan = plan_reload(home, &checkouts);
        let report = apply_reload(&store, &plan).await.unwrap();
        json!([report.synced, report.orphaned, report.errors.len()])
    };
    let run_python = async |mode: &str| {
        let mut command = tokio::process::Command::new("uv");
        command
            .args([
                "run",
                "--no-sync",
                "python",
                "-c",
                r#"
import json
import os
import sys
from gobby.agents.detection.registry import DetectionManifestRegistry
from gobby.mcp_proxy.tools.workflows._import import reload_cache
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.workflows.imports import sync_imported_workflows
from gobby.workflows.pipeline_loader import PipelineLoader

db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    if sys.argv[1] == "startup":
        report = sync_imported_workflows(db)
        result = [report["synced"], report["orphaned"], len(report["errors"])]
    else:
        result = reload_cache(
            PipelineLoader(db), db, project_path=sys.argv[2], project_id=sys.argv[3],
            detection_registry=DetectionManifestRegistry(db),
        )
finally:
    db.close()
print(json.dumps(result))
"#,
            ])
            .arg(mode)
            .arg(checkout)
            .arg(PROJECT.to_string())
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .env("HOME", home)
            .env("GOBBY_HOME", home)
            .env("DATABASE_URL", python._database.url())
            .env("GOBBY_TEST_PROTECT", "1")
            .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .expect("Python import oracle timed out")
            .expect("run the Python import oracle");
        assert!(
            output.status.success(),
            "Python import oracle exited {}",
            output.status
        );
        serde_json::from_slice::<Value>(&output.stdout).expect("Python import report")
    };
    let rows = async |db: &Client| -> Value {
        db.query_one(
            "SELECT COALESCE(jsonb_agg(jsonb_build_array(name, source, tags, project_id, deleted_at IS NOT NULL)
                                       ORDER BY name), '[]')
             FROM pipeline_definitions
             WHERE name IN ('registered-pipeline', 'fixture-global', 'reload-parity-pipeline')",
            &[],
        ).await.unwrap().get(0)
    };
    assert_eq!(run_native().await, json!([2, 0, 0]));
    assert_eq!(run_python("startup").await, json!([2, 0, 0]));
    assert_eq!(rows(&native.client).await, rows(&python.client).await);
    let directory = checkout.join(".gobby/workflows/pipelines");
    std::fs::remove_file(directory.join("fixture.yaml")).unwrap();
    let invalid = directory.join("invalid.yaml");
    std::fs::write(&invalid, "name: [").unwrap();
    assert_eq!(run_native().await, json!([1, 0, 1]));
    assert_eq!(run_python("startup").await, json!([1, 0, 1]));
    assert_eq!(rows(&native.client).await, rows(&python.client).await);
    std::fs::remove_file(invalid).unwrap();
    assert_eq!(run_native().await, json!([1, 1, 0]));
    assert_eq!(run_python("startup").await, json!([1, 1, 0]));
    assert_eq!(rows(&native.client).await, rows(&python.client).await);

    let scoped = checkout.join(".gobby/workflows");
    write_pipeline(&scoped, "reload-parity-pipeline");
    let mcp = native
        .reload(api_key(), PROJECT, json!({"project_id": PROJECT}))
        .await;
    let oracle = run_python("reload").await;
    assert_reload_details_match(&mcp, &oracle);
    assert_eq!(mcp["imported_workflows_synced"], 2);
    assert_eq!(rows(&native.client).await, rows(&python.client).await);

    std::fs::remove_file(directory.join("fixture.yaml")).unwrap();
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
            &native.http_state(),
            "127.0.0.1:9".parse().unwrap(),
            request,
        )
        .await
        .expect_err("native reload claim should answer");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let http: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(http["status"], "success");
    assert_eq!(http["message"], "Workflow cache reloaded");
    assert!(http["response_time_ms"].as_f64().is_some());
    assert_reload_details_match(&http["details"], &run_python("reload").await);
    assert_eq!(http["details"]["imported_workflows_retired"], 1);
    assert_eq!(rows(&native.client).await, rows(&python.client).await);
}

fn assert_reload_details_match(native: &Value, python: &Value) {
    assert_eq!(native["success"], true);
    assert_eq!(python["success"], true);
    for key in [
        "imported_workflows_synced",
        "imported_workflows_retired",
        "imported_workflow_sync_errors",
        "detection_manifests_reloaded",
    ] {
        assert_eq!(native[key], python[key], "reload mismatch in {key}");
    }
}
