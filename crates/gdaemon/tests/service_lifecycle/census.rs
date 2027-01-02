//! The worker start list matches the recorded Python runner census for the tasks it owns.
//!
//! The native fixture boots with the task-census recorder installed. The targets compared are
//! inventory tasks (`tests/contracts/runner_lifecycle.json`) that the worker ownership map
//! (`tests/contracts/runner_worker_ownership.json`) gives a start-list entry as a task of its own
//! (a row marked `"started_as": "awaited"` runs inline). The lifespan monitors are checked by
//! observing a pass from each.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gobby_test_support::full_daemon::FullDaemon;
use serde_json::{Value, json};

use super::{
    Case, MONITOR_PASSES, REPO_ROOT, WAIT, home_of, json_lines, read_json, start, test_hub,
    wait_until,
};

const CENSUS_LOG: &str = "logs/task-census.jsonl";
const OWNERSHIP: &str = "tests/contracts/runner_worker_ownership.json";
const LIFECYCLE: &str = "tests/contracts/runner_lifecycle.json";
// Order 2018 captured one start per target in two Python runs at 879e2f5b70db.
// Order 2019 confirmed the same counts in two native runs.
const PYTHON_START_COUNT: usize = 1;
const PYTHON_TARGETS: [&str; 14] = [
    "asyncio.base_events:BaseEventLoop._create_server_getaddrinfo",
    "gobby.mcp_proxy.manager:MCPClientManager._monitor_health",
    "gobby.runner_lifecycle:_serve_http",
    "gobby.servers.generation_endpoint_health:GenerationEndpointHealthCoordinator.run",
    "gobby.servers.websocket.native_publish:NativePublisher._sample_loop_lag",
    "gobby.servers.websocket.server:WebSocketServer.start",
    "gobby.servers.websocket.session_control:SessionControlMixin._cleanup_idle_sessions",
    "gobby.sessions.processor_lifecycle:ProcessorLifecycleMixin._loop",
    "gobby.terminals.composer_ledger:persist_ledger",
    "gobby.terminals.host_event_reader:event_reader_loop",
    "gobby.terminals.host_manager:TerminalHostManager._health_loop",
    "gobby.terminals.leases:TerminalLeaseRegistry._run_lifecycle_publication",
    "gobby.workflows.engine.core:RuleEngine.prewarm_skill_scripts",
    "uvicorn.lifespan.on:LifespanOn.main",
];
const MONITORS: [&str; 2] = [
    "InteractiveAttentionMonitor._check_attention",
    "SessionLivenessMonitor._check_sessions",
];
/// The settle after readiness, so the tasks the entries spawn late are recorded.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(15);

fn contract(path: &str) -> Value {
    read_json(&Path::new(REPO_ROOT).join(path))
}

/// Each compared target and the ownership row that owns it.
fn owned_targets() -> BTreeMap<String, (String, usize)> {
    let ownership = contract(OWNERSHIP);
    let lifecycle = contract(LIFECYCLE);
    let tasks: BTreeMap<&str, &Value> = lifecycle["tasks"]
        .as_array()
        .expect("the inventory's tasks")
        .iter()
        .filter_map(|task| Some((task["id"].as_str()?, task)))
        .collect();
    let mut targets = BTreeMap::new();
    for row in ownership["rows"].as_array().expect("the ownership rows") {
        // An entry op that awaits a start inline creates no task for the census to record.
        if row["owner_kind"] != json!("r5_start") || row["started_as"] == json!("awaited") {
            continue;
        }
        let Some(task_id) = row["id"].as_str().and_then(|id| id.strip_prefix("task:")) else {
            continue;
        };
        let Some(task) = tasks.get(task_id) else {
            continue;
        };
        if task["observed"] != json!(true) || task["disabled_in_profile"] == json!(true) {
            continue;
        }
        // The native external MCP owner takes this startup entry out of the worker list.
        let expected_starts = if row["entry"] == json!("mcp_connections") {
            0
        } else {
            PYTHON_START_COUNT
        };
        for key in task["census"].as_array().into_iter().flatten() {
            if let Some(target) = key.as_str().and_then(|key| key.rsplit('|').next()) {
                targets.insert(
                    target.to_owned(),
                    (row["id"].as_str().unwrap_or("").to_owned(), expected_starts),
                );
            }
        }
    }
    targets
}

/// Waits for the monitors' passes, then the settle; returns the recorded targets
/// and the monitors that passed.
fn observe(daemon: FullDaemon) -> (Vec<String>, Vec<String>) {
    let home = home_of(&daemon);
    let passed = wait_until(WAIT, || {
        let passes = json_lines(&home, MONITOR_PASSES);
        MONITORS
            .iter()
            .all(|monitor| passes.iter().any(|pass| pass["monitor"] == json!(monitor)))
    });
    assert!(passed, "the leg's lifespan monitors ran a pass");
    std::thread::sleep(SETTLE);
    let targets = json_lines(&home, CENSUS_LOG)
        .iter()
        .filter_map(|record| record["target"].as_str().map(str::to_owned))
        .collect();
    let monitors = json_lines(&home, MONITOR_PASSES)
        .iter()
        .filter_map(|pass| pass["monitor"].as_str().map(str::to_owned))
        .collect();
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    (targets, monitors)
}

/// The native leg starts every owned target as often as the captured Python leg did.
#[test]
fn the_worker_start_list_starts_the_python_legs_owned_tasks() {
    let Some(_url) = test_hub() else { return };
    let owned = owned_targets();
    assert_eq!(
        owned.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        BTreeSet::from(PYTHON_TARGETS),
        "the current owned targets match the recorded Python census"
    );
    let (native, native_monitors) = observe(start(Case {
        directives: json!({"census": true}),
        ..Case::default()
    }));
    assert!(!native.is_empty(), "the native leg recorded a census");
    for (target, (row, expected_starts)) in &owned {
        let count = native.iter().filter(|seen| *seen == target).count();
        assert_eq!(
            count, *expected_starts,
            "{target} ({row}) matches its worker start count under native ownership"
        );
    }
    for monitor in MONITORS {
        assert!(
            native_monitors.iter().any(|seen| seen == monitor),
            "the native leg runs {monitor}: {native_monitors:?}"
        );
    }
}
