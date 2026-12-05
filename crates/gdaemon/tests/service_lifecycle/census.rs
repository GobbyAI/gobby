//! Census parity for the worker start list: the tasks the start list's entries own are started
//! in the Rust leg as they are in the Python leg run in the same harness.
//!
//! Each leg boots with the task-census recorder installed. The targets compared are those of the
//! inventory tasks (`tests/contracts/runner_lifecycle.json`) that the worker ownership map
//! (`tests/contracts/runner_worker_ownership.json`) gives a start-list entry as a task of its own
//! (a row marked `"started_as": "awaited"` is awaited inline by its entry op), plus the lifespan
//! monitors, observed by their passes. Creator frames differ by design between the legs, as the
//! Rust leg starts each entry from its own op, so only the targets are compared.

use std::collections::BTreeMap;
use std::path::Path;

use gobby_test_support::full_daemon::FullDaemon;
use serde_json::{Value, json};

use super::{
    BOOTED, BOOTSTRAP, Case, GDAEMON, MONITOR_PASSES, REPO_ROOT, WAIT, home_of, json_lines,
    python_serve, read_json, seed, start, test_hub, wait_until,
};

const CENSUS_LOG: &str = "logs/task-census.jsonl";
const OWNERSHIP: &str = "tests/contracts/runner_worker_ownership.json";
const LIFECYCLE: &str = "tests/contracts/runner_lifecycle.json";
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
fn owned_targets() -> BTreeMap<String, String> {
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
        // A start its entry op awaits inline runs as no task of its own, so neither leg's census
        // can record it.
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
        for key in task["census"].as_array().into_iter().flatten() {
            if let Some(target) = key.as_str().and_then(|key| key.rsplit('|').next()) {
                targets.insert(
                    target.to_owned(),
                    row["id"].as_str().unwrap_or("").to_owned(),
                );
            }
        }
    }
    targets
}

/// The Python leg: a Python-mode serve, the runner serving directly.
fn start_python(case: Case) -> FullDaemon {
    FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&python_serve())
        .seed(seed(case))
        .start()
        .expect("the Python-leg daemon starts with the service lifecycle bootstrap")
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

fn census_case(python_leg: bool) -> Case {
    Case {
        directives: json!({"census": true}),
        python_leg,
        ..Case::default()
    }
}

/// Both legs record a census, the Python leg starts every owned target (the inventory observed
/// each one), the Rust leg starts each as many times as the Python leg, and both legs run the
/// lifespan monitors.
#[test]
fn the_worker_start_list_starts_the_python_legs_owned_tasks() {
    let Some(_url) = test_hub() else { return };
    let owned = owned_targets();
    assert!(
        !owned.is_empty(),
        "the ownership map gives the start list tasks"
    );
    let (python, python_monitors) = observe(start_python(census_case(true)));
    let (rust, rust_monitors) = observe(start(census_case(false)));
    assert!(
        !python.is_empty() && !rust.is_empty(),
        "both legs recorded a census: python {} record(s), rust {} record(s)",
        python.len(),
        rust.len()
    );
    let mut differences = Vec::new();
    for (target, row) in &owned {
        let in_python = python.iter().filter(|seen| *seen == target).count();
        let in_rust = rust.iter().filter(|seen| *seen == target).count();
        if in_python == 0 || in_python != in_rust {
            differences.push(format!(
                "{target} ({row}): python {in_python}, rust {in_rust}"
            ));
        }
    }
    println!(
        "service lifecycle census parity: {} owned target(s), {} difference(s)",
        owned.len(),
        differences.len()
    );
    assert!(
        differences.is_empty(),
        "the Python leg starts every owned task and the Rust leg starts each as often:\n{}",
        differences.join("\n")
    );
    for monitor in MONITORS {
        assert!(
            python_monitors.iter().any(|seen| seen == monitor)
                && rust_monitors.iter().any(|seen| seen == monitor),
            "both legs run {monitor}: python {python_monitors:?}, rust {rust_monitors:?}"
        );
    }
}
