//! A whole Rust-mode serve runs the recovery order over its worker: the listeners answer while
//! the order is parked, a whole start drains with the bind instant, and the default serve runs no
//! recovery op at all.
//!
//! The serve is `examples/rust_runner_serve_fixture` (Rust mode) or the real gdaemon at its
//! default, on the full-daemon harness, with the backend script set to the fixture worker
//! `tests/fixtures/recovery_worker.py`. Tests print the skip line and return when `DATABASE_URL`
//! is unset.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_test_support::full_daemon::{FullDaemon, SeedContext, test_hub_url_or_skip};
use gobby_test_support::http_sender::{agent, get_status};
use serde_json::{Value, json};

use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const FIXTURE_WORKER: &str = "crates/gdaemon/tests/fixtures/recovery_worker.py";
/// The file the fixture worker writes at process entry.
const BOOTED: &str = "fixture-booted";
const DRAIN: &str = "recovery.hook_inbox_drain";
/// The harness's readiness ceiling: a red case whose order never runs waits all of it.
const RECOVERY_WAIT: Duration = Duration::from_secs(300);
/// How long the dormancy case lets the worker run before it reads the records.
const SETTLE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);
const ROUTE_OVERRIDE: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def native_row(data):
    data.setdefault("front_door", {}).setdefault("routes", {})["startup_progress"] = "native"


update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", native_row)
"#;

fn test_hub() -> Option<String> {
    test_hub_url_or_skip(&|name| std::env::var(name).ok())
}

fn rust_serve() -> PathBuf {
    let example = Path::new(GDAEMON)
        .parent()
        .expect("the target directory")
        .join("examples/rust_runner_serve_fixture");
    assert!(
        example.is_file(),
        "build the examples first: {} is missing",
        example.display()
    );
    example
}

fn now_ms() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

/// The installed-user seed, then the fixture script, then, for the Rust leg, the native
/// startup-progress row.
fn seed(
    script: Value,
    native_row: bool,
) -> impl FnOnce(&SeedContext<'_>) -> Result<String, String> {
    move |context| {
        let key = python_seed(context)?;
        std::fs::write(context.home.join("fixture.json"), script.to_string())
            .map_err(|error| format!("write the fixture script: {error}"))?;
        if native_row {
            let output = Command::new(context.python)
                .arg("-c")
                .arg(ROUTE_OVERRIDE)
                .arg(context.home)
                .current_dir(context.repo_root)
                .env("GOBBY_HOME", context.home)
                .env("GOBBY_TEST_PROTECT", "1")
                .env("PYTHONPATH", context.repo_root.join("src"))
                .output()
                .map_err(|error| format!("run the route override: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "the route override exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        Ok(key)
    }
}

fn start(serve: Option<&Path>, script: Value) -> FullDaemon {
    let builder = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(FIXTURE_WORKER)
        .ready_on_file(BOOTED);
    let builder = match serve {
        Some(binary) => builder.serve_binary(binary).seed(seed(script, true)),
        None => builder.seed(seed(script, false)),
    };
    builder
        .start()
        .expect("the daemon starts with the fixture worker")
}

/// The daemon's home: the harness root's `home` subdirectory.
fn home(daemon: &FullDaemon) -> PathBuf {
    daemon.home().join("home")
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn records(daemon: &FullDaemon) -> Vec<Value> {
    lines(&home(daemon).join("ops.jsonl"))
}

fn first_op(daemon: &FullDaemon, op: &str) -> Option<Value> {
    records(daemon)
        .into_iter()
        .find(|record| record["kind"] == json!("op") && record["name"] == json!(op))
}

fn startup_progress_url(daemon: &FullDaemon) -> String {
    format!("{}/api/admin/startup-progress", daemon.front_door())
}

/// Whether the front door accepted a connection and answered the row with any status.
fn front_door_answers(daemon: &FullDaemon) -> bool {
    get_status(&startup_progress_url(daemon)).is_ok()
}

/// `GET /api/admin/startup-progress`: the status and the body of a 2xx answer, or `None`.
fn startup_progress(daemon: &FullDaemon) -> Option<(u16, Value)> {
    let response = agent().get(&startup_progress_url(daemon)).call().ok()?;
    let status = response.status();
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

fn recovery_pending(daemon: &FullDaemon) -> Option<bool> {
    startup_progress(daemon).and_then(|(_, body)| body["restart_recovery_pending"].as_bool())
}

fn wait_until(ceiling: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + ceiling;
    loop {
        if probe() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// The listeners answer while the order's drain is parked, and the row reports recovery
/// pending until the drain is released and the order ends.
#[test]
fn listeners_answer_while_the_drain_is_parked() {
    let Some(_url) = test_hub() else { return };
    let serve = rust_serve();
    let daemon = start(Some(&serve), json!({(DRAIN): {"park": true}}));
    let home = home(&daemon);
    let answered = wait_until(RECOVERY_WAIT, || {
        startup_progress(&daemon).is_some_and(|(status, _)| status == 200)
    });
    assert!(
        answered,
        "the front door answers the startup-progress row with 200"
    );
    let parked = wait_until(RECOVERY_WAIT, || home.join("op-parked").exists());
    let while_parked = startup_progress(&daemon);
    std::fs::write(home.join("op-release"), "").expect("release the parked drain");
    assert!(parked, "the order's drain parked");
    let (status, body) = while_parked.expect("the row answers while the drain is parked");
    assert_eq!(status, 200, "the row answers 200 while the drain is parked");
    assert_eq!(
        body["restart_recovery_pending"],
        json!(true),
        "recovery is pending while the drain is parked"
    );
    let ready = wait_until(RECOVERY_WAIT, || recovery_pending(&daemon) == Some(false));
    assert!(ready, "the row reports recovery ready once the order ends");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A whole start drains with the bind instant: after the launch, no later than the first
/// accepted connection, and before the last phase's reply.
#[test]
fn a_whole_start_drains_with_the_bind_instant() {
    let Some(_url) = test_hub() else { return };
    let serve = rust_serve();
    let launched_ms = now_ms();
    let daemon = start(Some(&serve), json!({}));
    let mut connected_ms = None;
    let answered = wait_until(RECOVERY_WAIT, || {
        let answered = front_door_answers(&daemon);
        if answered {
            connected_ms = Some(now_ms());
        }
        answered
    });
    assert!(answered, "the front door accepts a connection");
    let drained = wait_until(RECOVERY_WAIT, || first_op(&daemon, DRAIN).is_some());
    assert!(drained, "the order's drain ran");
    let drain = first_op(&daemon, DRAIN).expect("the drain was recorded");
    let horizon = drain["params"]["restart_horizon_ms"]
        .as_i64()
        .expect("the drain carries its horizon");
    let connected_ms = connected_ms.expect("the connection instant was taken");
    assert!(
        launched_ms <= horizon && horizon <= connected_ms,
        "the horizon {horizon} lies between the launch {launched_ms} and the first accepted \
         connection {connected_ms}"
    );
    let phase_end = records(&daemon)
        .into_iter()
        .find(|record| {
            record["kind"] == json!("phase") && record["name"] == json!("runtime_services")
        })
        .and_then(|record| record["ms"].as_i64())
        .expect("the worker recorded its runtime_services phase");
    assert!(
        horizon <= phase_end,
        "the horizon {horizon} comes before the phase-5 reply {phase_end}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// The real gdaemon at its default runs no recovery op: the fixture starts unmarked and records
/// no op.
#[test]
fn the_default_serve_runs_no_recovery_op() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(None, json!({}));
    let home = home(&daemon);
    // Watch the settle window for any record or marked boot; none may come.
    let marked = |boot: &Value| boot["marked"] == json!(true);
    wait_until(SETTLE, || {
        !records(&daemon).is_empty() || lines(&home.join("boots.jsonl")).iter().any(marked)
    });
    let boots = lines(&home.join("boots.jsonl"));
    assert!(!boots.is_empty(), "the fixture worker booted");
    assert!(
        boots.iter().all(|boot| boot["marked"] == json!(false)),
        "no worker was started with the marker: {boots:?}"
    );
    assert_eq!(
        records(&daemon),
        Vec::<Value>::new(),
        "no phase or op was recorded"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
