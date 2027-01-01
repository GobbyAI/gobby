use std::collections::BTreeSet;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use gobby_core::bootstrap::backend_ports;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, POLICY_PROBE_BOOTSTRAP,
    RECORDING_SERVER, RECORDING_TOOL, SEED_PROJECT_ID, seed_project, seed_recording_server,
};
use crate::mcp_gw2_agent::{CALL_PATH, OTHER_PROJECT, events, mark, poll_fixture, post};

const DEFINITION: &str = "synthetic-served-cold-inventory";
const PROJECT_SERVER: &str = "evaluation-project-peer";
const FOREIGN_SERVER: &str = "evaluation-foreign-peer";
const CACHED_TOOL: &str = "cached-only-tool";

#[test]
fn served_cold_evaluation_uses_scoped_native_inventory_without_worker_connections() {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_project(context, OTHER_PROJECT, "evaluation-foreign")?;
                seed_recording_server(context)?;
                std::fs::write(context.home.join("gw2-count-connections"), [])
                    .map_err(|error| format!("enable the worker connection probe: {error}"))
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[NATIVE_EXTERNAL_FIXTURE, "gobby-workflows:evaluate_agent"],
    );
    for (server, project) in [
        (PROJECT_SERVER, SEED_PROJECT_ID),
        (FOREIGN_SERVER, OTHER_PROJECT),
    ] {
        assert_eq!(
            harness.execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, command, args)
                 SELECT gen_random_uuid(), $1, $2::text::uuid, transport, command, args
                 FROM mcp_servers WHERE name = $3",
                &[&server, &project, &RECORDING_SERVER],
            ),
            1
        );
    }
    let global = format!("{RECORDING_SERVER}:{RECORDING_TOOL}");
    let own = format!("{PROJECT_SERVER}:{RECORDING_TOOL}");
    let foreign = format!("{FOREIGN_SERVER}:{RECORDING_TOOL}");
    let cached = format!("{PROJECT_SERVER}:{CACHED_TOOL}");
    let definition = json!({
        "name": DEFINITION,
        "prompts": {"agent": "Synthetic served inventory fixture."},
        "workflows": {"rule_selectors": {}},
        "blocked_mcp_tools": [global, own, foreign, cached],
    });
    assert_eq!(
        harness.execute(
            "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
             VALUES (gen_random_uuid(), $1, true, 'installed', '[]'::jsonb, $2)",
            &[&DEFINITION, &definition],
        ),
        1
    );
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let headers = agent.headers();
    let request = json!({
        "server_name": "gobby-workflows",
        "tool_name": "evaluate_agent",
        "project_id": OTHER_PROJECT,
        "arguments": {"name": DEFINITION},
    });
    let evaluate = || {
        let (status, answer) = post(&harness, CALL_PATH, &headers, &request);
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["success"], true, "{answer}");
        answer
    };
    let before = mark(&harness);
    let backend_events = harness.backend_log().len();
    let worker_connections = accepted_connections(&harness);
    for server in [RECORDING_SERVER, PROJECT_SERVER, FOREIGN_SERVER] {
        assert!(
            cached_tools(&harness, server).is_empty(),
            "{server} was warm"
        );
    }

    let cold = evaluate();
    assert_eq!(
        findings(&cold),
        BTreeSet::from([
            ("UNKNOWN_MCP_SERVER", foreign.as_str()),
            ("UNKNOWN_MCP_TOOL", cached.as_str()),
        ]),
        "{cold}"
    );
    assert_eq!(cached_tools(&harness, RECORDING_SERVER), [RECORDING_TOOL]);
    assert_eq!(cached_tools(&harness, PROJECT_SERVER), [RECORDING_TOOL]);

    // The peer still offers its original tool. Only the cache knows this name.
    assert_eq!(
        harness.execute(
            "UPDATE tools SET name = $1 WHERE name = $2 AND mcp_server_id =
             (SELECT id FROM mcp_servers WHERE name = $3)",
            &[&CACHED_TOOL, &RECORDING_TOOL, &PROJECT_SERVER],
        ),
        1
    );
    let warm = evaluate();
    assert_eq!(
        findings(&warm),
        BTreeSet::from([
            ("UNKNOWN_MCP_SERVER", foreign.as_str()),
            ("UNKNOWN_MCP_TOOL", own.as_str()),
        ]),
        "{warm}"
    );
    assert_eq!(cached_tools(&harness, PROJECT_SERVER), [CACHED_TOOL]);
    assert!(cached_tools(&harness, FOREIGN_SERVER).is_empty());
    assert!(
        harness.recorded_calls().is_empty(),
        "evaluation called a peer tool"
    );
    for event in ["context_request", "op", "call_request", "dispatch"] {
        assert!(
            events(&harness, &before, event).is_empty(),
            "worker {event}"
        );
    }
    let worker_log = harness.backend_log();
    let events_since_evaluation = &worker_log[backend_events..];
    assert!(
        events_since_evaluation
            .iter()
            .all(|event| event["event"] != "request" || event["path"] != CALL_PATH),
        "evaluation reached the worker on an existing HTTP connection"
    );
    assert_eq!(
        events_since_evaluation
            .iter()
            .filter(|event| event["event"] == "worker_connection")
            .count(),
        0,
        "evaluation opened a worker HTTP connection; worker events: {:?}",
        events_since_evaluation
            .iter()
            .map(|event| (&event["event"], &event["path"]))
            .collect::<Vec<_>>(),
    );

    // A bare connection proves the probe observes accepts before HTTP routing.
    let bootstrap =
        gobby_daemon::serve::load_enabled_bootstrap(&harness.gobby_home().join("bootstrap.yaml"))
            .expect("the isolated bootstrap");
    let (port, _) = backend_ports(bootstrap.daemon_port, bootstrap.websocket_port)
        .expect("the isolated worker HTTP port");
    drop(TcpStream::connect(("127.0.0.1", port)).expect("connect to the isolated worker"));
    assert!(
        poll_fixture(Instant::now() + Duration::from_secs(5), || {
            (accepted_connections(&harness) > worker_connections).then_some(())
        })
        .is_some(),
        "the worker connection probe missed a bare connection"
    );
}

fn findings(answer: &Value) -> BTreeSet<(&str, &str)> {
    answer["result"]["items"]
        .as_array()
        .expect("evaluation findings")
        .iter()
        .filter(|item| item["layer"] == "semantics")
        .map(|item| {
            (
                item["code"].as_str().expect("finding code"),
                item["detail"]["ref"].as_str().expect("finding reference"),
            )
        })
        .collect()
}

fn cached_tools(harness: &GatewayHarness, server: &str) -> Vec<String> {
    harness
        .query(
            "SELECT t.name FROM tools t JOIN mcp_servers s ON s.id = t.mcp_server_id
             WHERE s.name = $1 ORDER BY t.name",
            &[&server],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

fn accepted_connections(harness: &GatewayHarness) -> usize {
    harness
        .backend_log()
        .iter()
        .filter(|event| event["event"] == "worker_connection")
        .count()
}
