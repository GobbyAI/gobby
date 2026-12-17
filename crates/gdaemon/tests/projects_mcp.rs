//! The recorded hub project list through the production registry and REST gateway.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::Extensions;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID, seed_session,
};

const SERVER: &str = "gobby-hub";
const TOOL: &str = "list_all_projects";
const TOOL_KEY: &str = "gobby-hub:list_all_projects";
const PATH: &str = "/api/mcp/gobby-hub/tools/list_all_projects";
const PERSONAL_PROJECT: &str = "00000000-0000-0000-0000-000000060887";

const RECORDINGS: [(&str, Option<&str>); 3] = [
    (
        include_str!("../../../tests/contracts/v3/projects_hub_list_all_default.json"),
        Some("450ed9f4-e89c-550f-9ab4-fc3c5dd36e1b"),
    ),
    (
        include_str!("../../../tests/contracts/v3/projects_hub_list_all_include_system.json"),
        Some("d971b56b-3faa-54b1-b596-036456d103e0"),
    ),
    (
        include_str!("../../../tests/contracts/v3/projects_hub_list_all_unknown_argument.json"),
        None,
    ),
];

fn assert_dormant_registration() {
    // The registry is composed without connecting to the database.
    let pool = Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-projects-mcp-registry-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("lazy registry test pool");
    let registry = production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::new(pool),
        services: &mut Extensions::new(),
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    })
    .expect("production MCP registry");

    assert!(
        registry.tool(SERVER, TOOL).is_some(),
        "the production MCP registry must compose {TOOL_KEY}"
    );
    assert_eq!(
        BackendTable::compiled_default(&registry).backend(SERVER, TOOL),
        Backend::Proxy,
        "the tool stays on Proxy until the Projects checkpoint"
    );
}

#[test]
fn recorded_project_listing_uses_the_native_tool_without_python_dispatch() {
    assert_dormant_registration();
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_session(
                    context,
                    "450ed9f4-e89c-550f-9ab4-fc3c5dd36e10",
                    SEED_MACHINE_ID,
                    PERSONAL_PROJECT,
                )
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            ..HarnessOptions::default()
        },
        &[TOOL_KEY],
    );
    let headers = json!({"Authorization": format!("Bearer {}", harness.operator_key())});

    for (recording, fixture_project) in RECORDINGS {
        let case: Value = serde_json::from_str(recording).expect("the Projects recording is JSON");
        let name = case["name"].as_str().expect("the recording has a name");
        let invocation = &case["invocation"];
        assert_eq!(invocation["transport"], "rest", "{name}");
        assert_eq!(invocation["server"], SERVER, "{name}");
        assert_eq!(invocation["tool"], TOOL, "{name}");
        assert_eq!(case["mask"], json!([]), "{name} has an exact reply");
        if let Some(project) = fixture_project {
            assert_eq!(case["seed"], json!([{"project": {}}]), "{name}");
            harness.execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&project, &name],
            );
        }

        let backend_start = harness.backend_log().len();
        let policy_start = harness.policy_log().len();
        let (status, response) = harness.request(
            "POST",
            PATH,
            headers.clone(),
            invocation["arguments"].clone(),
        );
        assert_eq!(status, 200, "{name}: {response}");
        assert_eq!(response, case["response"], "{name}");
        let backend = harness.backend_log();
        assert!(
            backend[backend_start..].is_empty(),
            "{name} reached the Python MCP backend: {:?}",
            &backend[backend_start..]
        );
        assert!(
            harness.policy_log()[policy_start..]
                .iter()
                .all(|event| event["event"] != "call_request"),
            "{name} must not reach Python's compatibility dispatch"
        );

        if let Some(project) = fixture_project {
            harness.execute(
                "DELETE FROM projects WHERE id = $1::text::uuid",
                &[&project],
            );
        }
    }
    harness.teardown();
}
