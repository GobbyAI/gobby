//! A whole Rust-mode serve runs the recovery order over its worker: the listeners answer while
//! the order is parked, and a whole start drains with the bind instant.
//!
//! The full-daemon harness uses `examples/rust_runner_serve_fixture` with the backend script set to
//! `tests/fixtures/recovery_worker.py`. Tests print the skip line and return when `DATABASE_URL`
//! is unset.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_test_support::full_daemon::{FullDaemon, SeedContext, test_hub_url_or_skip};
use gobby_test_support::http_sender::{agent, get_status};
use serde_json::{Value, json};

use super::common::rust_serve;
use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const FIXTURE_WORKER: &str = "crates/gdaemon/tests/fixtures/recovery_worker.py";
/// The file the fixture worker writes at process entry.
const BOOTED: &str = "fixture-booted";
const DRAIN: &str = "recovery.hook_inbox_drain";
/// The harness's readiness ceiling: a red case whose order never runs waits all of it.
const RECOVERY_WAIT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(100);
const ROUTE_OVERRIDE: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def native_row(data):
    routes = data.setdefault("front_door", {}).setdefault("routes", {})
    routes["startup_progress"] = "native"
    if sys.argv[2] == "proxy-hooks":
        routes["hooks"] = "proxy"


update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", native_row)
"#;

fn test_hub() -> Option<String> {
    test_hub_url_or_skip(&|name| std::env::var(name).ok())
}

fn now_ms() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

/// Seed the installed user and fixture script, then route startup progress to Rust.
fn seed(script: Value) -> impl FnOnce(&SeedContext<'_>) -> Result<String, String> {
    seed_with_hook_route(script, false)
}

fn seed_with_hook_route(
    script: Value,
    proxy_hooks: bool,
) -> impl FnOnce(&SeedContext<'_>) -> Result<String, String> {
    move |context| {
        let key = python_seed(context)?;
        std::fs::write(context.home.join("fixture.json"), script.to_string())
            .map_err(|error| format!("write the fixture script: {error}"))?;
        let output = Command::new(context.python)
            .arg("-c")
            .arg(ROUTE_OVERRIDE)
            .arg(context.home)
            .arg(if proxy_hooks {
                "proxy-hooks"
            } else {
                "default-hooks"
            })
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
        Ok(key)
    }
}

fn start(script: Value) -> FullDaemon {
    FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(FIXTURE_WORKER)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(seed(script))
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
    let daemon = start(json!({(DRAIN): {"park": true}}));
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
    let launched_ms = now_ms();
    let daemon = start(json!({}));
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

#[cfg(unix)]
#[test]
fn startup_leaves_project_metadata_recovery_dormant() {
    assert_project_metadata_recovery_dormant(true);
}

#[cfg(unix)]
#[test]
fn startup_leaves_project_metadata_recovery_dormant_under_native_hooks() {
    assert_project_metadata_recovery_dormant(false);
}

#[cfg(unix)]
fn assert_project_metadata_recovery_dormant(proxy_hooks: bool) {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let Some(_url) = test_hub() else { return };
    const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
    const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
    const CANDIDATE: &str = r#"{"id":"00000000-0000-0000-0000-000000000e2e","name":"Staged"}"#;
    const CHECKOUT: &str = "recovery-checkout";
    let record = serde_json::to_vec(&json!({
        "operation_id": "f3722c1c-dd90-4f7b-a316-27663db20312",
        "project_id": PROJECT,
        "predecessor": null,
        "candidate": {
            "bytes": CANDIDATE,
            "sha256": "80482dda19534228b6ea874571d7c2d50499bd30d163bda98da8646323fa64f4",
        }
    }))
    .unwrap();
    let seed_record = record.clone();
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(FIXTURE_WORKER)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(move |context| {
            let operator_key = seed_with_hook_route(json!({}), proxy_hooks)(context)?;
            if !proxy_hooks {
                let inbox = context.home.join("hooks/inbox");
                let envelope = json!({
                    "schema_version": 1,
                    "enqueued_at": "2026-11-28T00:00:00Z",
                    "critical": false,
                    "response_capability": "hook-response.v1",
                    "hook_type": "Notification",
                    "source": "claude",
                    "input_data": {"machine_id": MACHINE, "message": "metadata recovery fixture"},
                    "headers": {},
                });
                fs::create_dir_all(&inbox)
                    .and_then(|()| {
                        fs::write(
                            inbox.join("metadata-observation.json"),
                            envelope.to_string(),
                        )
                    })
                    .map_err(|error| format!("write the Native recovery envelope: {error}"))?;
            }
            let checkout = context.project_dir.join(CHECKOUT);
            let metadata = checkout.join(".gobby");
            let journal = metadata.join(".project-update-recovery");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&journal)
                .map_err(|error| format!("create the recovery fixture: {error}"))?;
            for (path, bytes) in [
                (metadata.join("project.json"), CANDIDATE.as_bytes()),
                (journal.join("pending.json"), seed_record.as_slice()),
            ] {
                fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                    .and_then(|mut file| file.write_all(bytes))
                    .map_err(|error| format!("write the recovery fixture {path:?}: {error}"))?;
            }
            let root = checkout
                .canonicalize()
                .map_err(|error| format!("resolve the fixture checkout: {error}"))?;
            let root = root.to_str().expect("fixture checkout path is UTF-8");
            let mut connection =
                gobby_core::postgres::connect_readwrite_without_grant(context.database_url)
                    .map_err(|error| format!("open the isolated run database: {error}"))?;
            let rebound = connection
                .execute(
                    "UPDATE project_checkouts SET root_path = $3
                     WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
                    &[&MACHINE, &PROJECT, &root],
                )
                .map_err(|error| format!("rebind the recovery fixture checkout: {error}"))?;
            if rebound != 1 {
                return Err(format!(
                    "expected one recovery fixture binding, updated {rebound}"
                ));
            }
            Ok(operator_key)
        })
        .start()
        .expect("the daemon starts with pending project metadata");

    assert!(wait_until(RECOVERY_WAIT, || {
        recovery_pending(&daemon) == Some(false)
            && if proxy_hooks {
                first_op(&daemon, DRAIN).is_some()
            } else {
                home(&daemon)
                    .join("hooks/inbox/processed")
                    .read_dir()
                    .is_ok_and(|entries| {
                        entries.filter_map(Result::ok).any(|entry| {
                            fs::read(entry.path())
                                .ok()
                                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                                .is_some_and(|marker| {
                                    marker["envelope_id"] == "metadata-observation"
                                        && marker["status"] == "processed"
                                })
                        })
                    })
            }
    }));
    if !proxy_hooks {
        assert!(first_op(&daemon, DRAIN).is_none());
        assert!(
            !home(&daemon)
                .join("hooks/inbox/metadata-observation.json")
                .exists()
        );
    }
    let metadata = daemon
        .run_root()
        .join("project")
        .join(CHECKOUT)
        .join(".gobby");
    assert_eq!(
        fs::read(metadata.join("project.json")).unwrap(),
        CANDIDATE.as_bytes(),
    );
    assert_eq!(
        fs::read(metadata.join(".project-update-recovery/pending.json")).unwrap(),
        record,
    );
    assert!(!daemon.teardown().expect("teardown").processes_alive_at_drop);
}
