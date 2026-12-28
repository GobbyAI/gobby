//! Full-daemon harness tests: this checkout's gdaemon
//! and Python worker on a per-run database of the isolated test hub. When `DATABASE_URL` is
//! unset, the database-backed cases fail.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use gobby_core::grant::{encode_grant_header, parse_grant_json};
use gobby_test_support::corpus_v2::{load_all_cases, load_manifest};
use gobby_test_support::database::{create_database, database_exists};
use gobby_test_support::full_daemon::{
    FullDaemon, FullDaemonError, SeedContext, TeardownStep, pid_alive, processes_in_run,
    required_test_hub_url,
};
#[cfg(unix)]
use gobby_test_support::http_sender::post_json;
use gobby_test_support::http_sender::{
    Credentials, agent, classify_response, get_status, send_case,
};
#[cfg(unix)]
use gobby_test_support::hub_guard::operator_home;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, maintenance_url};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    WebSocketStream, tungstenite::Message, tungstenite::client::IntoClientRequest,
};

#[cfg(unix)]
use super::common::rust_serve;

#[cfg(unix)]
#[path = "full_daemon/codex_window.rs"]
mod codex_window;

#[cfg(unix)]
#[path = "full_daemon/tasks_mcp_activation.rs"]
mod tasks_mcp_activation;

#[cfg(unix)]
#[path = "full_daemon/tasks_activation.rs"]
mod tasks_activation;

#[cfg(unix)]
#[path = "full_daemon/lease_loss.rs"]
mod lease_loss;

#[cfg(unix)]
#[path = "full_daemon/memory_serve.rs"]
mod memory_serve;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";
const PROJECT_ID: &str = "00000000-0000-0000-0000-000000000e2e";
/// A loopback test hub on a port that is not shared, so a rehearsal profile may name it.
const REHEARSAL_URL: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:61503/gobby_test";
const REHEARSAL_PORT: u16 = 61503;
/// The 13 v2 cases the full daemon replays on code defaults, in manifest order.
const DORMANCY_CASES: [&str; 13] = [
    "health_ok",
    "config_schema",
    "config_values",
    "tasks_list",
    "runtime_handshake_challenge",
    "runtime_handshake",
    "auth_missing_auth",
    "auth_missing_grant",
    "auth_forged_identity",
    "hooks_execute_ok",
    "hooks_execute_replay",
    "hooks_execute_below_floor",
    "hooks_execute_bad_schema",
];

/// The test hub URL from the process environment. Always `Some`: a missing hub panics.
fn test_hub() -> Option<String> {
    Some(required_test_hub_url())
}

/// The e2e fixture's database state, applied to the run database outside pytest: the canonical
/// user and machine rows, the runtime rows of `_seed_e2e_runtime_state`, and the local operator
/// key minted by `ensure_local_api_key` (tests/e2e/conftest.py:547-612,
/// tests/e2e/test_runtime_boundary.py:76-84, tests/contracts/test_http_corpus.py:43-68). The key
/// is printed as the last line of stdout.
const SEED_SCRIPT: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.config.bootstrap_io import read_bootstrap_yaml
from gobby.storage.api_keys import ensure_local_api_key
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.e2e.conftest import _seed_e2e_runtime_state, build_e2e_project
from tests.e2e.test_runtime_boundary import E2E_MACHINE_ID, _seed_identity_rows
from tests.fixtures.postgres import (
    TEST_USER_EMAIL,
    TEST_USER_ID,
    TEST_USER_NAME,
    TEST_USER_PASSWORD_HASH,
)

url = os.environ["SEED_DATABASE_URL"]
home, project, host_dir = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
db = PostgresHubDatabase(url)
db.execute(
    """
    INSERT INTO users (id, email, name, password_hash)
    VALUES (%s, %s, %s, %s)
    ON CONFLICT (id) DO NOTHING
    """,
    (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
)
_seed_identity_rows(db, E2E_MACHINE_ID, TEST_USER_ID)
build_e2e_project(project)
_seed_e2e_runtime_state(db, project, terminal_host_socket_dir=host_dir)
ensure_local_api_key(db, E2E_MACHINE_ID, home / "bootstrap.yaml")
key = read_bootstrap_yaml(home / "bootstrap.yaml")["api_key"]
print(json.dumps({"operator_key": key}))
"#;

/// The seed interpreter's fixed PATH on Unix. Windows has no such system PATH, and the harness
/// refuses to launch there before the seed runs.
#[cfg(unix)]
const SEED_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(windows)]
const SEED_PATH: &str = "";

/// The installed-user seed step: runs [`SEED_SCRIPT`] on the checkout's interpreter. Shared
/// with the loopback tests in this suite binary. The run database URL carries a password, so
/// it reaches the seed through its environment and never through its argument list.
pub(crate) fn python_seed(context: &SeedContext<'_>) -> Result<String, String> {
    let output = Command::new(context.python)
        .arg("-c")
        .arg(SEED_SCRIPT)
        .arg(context.home)
        .arg(context.project_dir)
        .arg(context.terminal_host_dir)
        .current_dir(context.repo_root)
        .env_clear()
        .env("SEED_DATABASE_URL", context.database_url)
        .env("PATH", SEED_PATH)
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("run the seed interpreter: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "the seed exited with {}:\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let last = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "the seed printed no operator key".to_owned())?;
    let value: Value =
        serde_json::from_str(last).map_err(|error| format!("the seed's output: {error}"))?;
    value["operator_key"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "the seed's output names no operator_key".to_owned())
}

/// Start the full daemon from this checkout with the process environment.
fn start_daemon() -> Result<FullDaemon, FullDaemonError> {
    FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(python_seed)
        .start()
}

/// The grant credential's headers: the operator bearer, then the presented grant, as the Python
/// harness's `grant_headers` builds them (tests/e2e/test_runtime_boundary.py:734-765).
///
/// The handshake waits [`ADMISSION_WAIT`] rather than the replay's ten seconds: issuing the
/// grant creates a database role, and on a shared test hub under whole-suite load that role
/// write can queue past ten seconds behind other runs' catalog changes.
fn grant_headers(daemon: &FullDaemon) -> Vec<(String, String)> {
    let body = json!({"machine_id": MACHINE_ID, "project_id": PROJECT_ID});
    let url = format!("{}/api/runtime/handshake", daemon.front_door());
    let response = match agent()
        .post(&url)
        .timeout(ADMISSION_WAIT)
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .send_json(&body)
    {
        Ok(response) => response,
        Err(error) => {
            let text = error.to_string();
            error
                .into_response()
                .unwrap_or_else(|| panic!("the handshake answers: {text}"))
        }
    };
    let status = response.status();
    let payload: Value = response.into_json().expect("the handshake body is JSON");
    assert_eq!(status, 200, "the handshake was refused: {payload}");
    let grant = parse_grant_json(payload["grant"].to_string().as_bytes())
        .expect("the handshake grant parses");
    let encoded = encode_grant_header(&grant).expect("the grant encodes");
    vec![
        (
            "Authorization".to_owned(),
            format!("Bearer {}", daemon.operator_key()),
        ),
        ("X-Gobby-Runtime-Grant".to_owned(), encoded),
        (
            "X-Gobby-Machine-Id".to_owned(),
            grant.principal.machine_id.clone(),
        ),
        (
            "X-Gobby-Caller-Project-Id".to_owned(),
            grant.principal.project_id.clone(),
        ),
        (
            "X-Gobby-Project-Id".to_owned(),
            grant.principal.project_id.clone(),
        ),
    ]
}

/// A rehearsal profile under `dir`, written owner-only unless `mode` says otherwise.
fn write_profile(
    dir: &Path,
    gobby_home: &Path,
    host: &str,
    port: u16,
    identifier: Option<&str>,
    mode: u32,
) -> PathBuf {
    let path = dir.join("rehearsal-profile.json");
    let mut body = json!({
        "gobby_home": gobby_home.display().to_string(),
        "postgres_host": host,
        "services": {"postgres": {"port": port}},
    });
    if let Some(identifier) = identifier {
        body["postgres_system_identifier"] = Value::String(identifier.to_owned());
    }
    fs::write(&path, body.to_string()).expect("write the profile");
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod the profile");
    #[cfg(windows)]
    let _ = mode; // Windows has no mode bits to set; the guard refuses such a profile there.
    path
}

/// The guard's verdict as `accept:<mode>` or `refuse:<rule>`.
fn verdict(url: &str, profile: Option<&Path>) -> String {
    match check_test_hub(Some(url), &|_| None, profile) {
        Ok(guard) => match guard.mode {
            GuardMode::TestHub => "accept:test_hub".to_owned(),
            GuardMode::Rehearsal => "accept:rehearsal".to_owned(),
        },
        Err(error) => format!("refuse:{}", error.rule),
    }
}

#[test]
fn refused_database_url_fails_before_any_override_is_set() {
    let live = "postgresql://gobby:gobby@localhost:60891/gobby";
    // A missing gdaemon path would fail at spawn; the guard must refuse first.
    let result = FullDaemon::builder(Path::new("/nonexistent/gdaemon"), Path::new(REPO_ROOT))
        .environment(move |name| (name == "DATABASE_URL").then(|| live.to_owned()))
        .seed(python_seed)
        .start();
    match result {
        Err(FullDaemonError::Guard(error)) => assert_eq!(error.rule, "R3"),
        Err(other) => panic!("the guard must refuse before any spawn, got {other}"),
        Ok(_) => panic!("the live hub must never start a daemon"),
    }
    assert!(
        std::env::var_os("GOBBY_ALLOW_WORKTREE_DAEMON").is_none(),
        "the test process's own environment never receives the override"
    );
}

/// Set in the re-executed test binary, which plays the owner that dies without teardown.
const OWNER_CHILD: &str = "GOBBY_HARNESS_OWNER_CHILD";

/// A process the test starts in a run's root. Killed and reaped on drop, so a failing assertion
/// never leaves it behind.
struct Stray(std::process::Child);

impl Drop for Stray {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether the teardown error text names `pid` as a whole number in its bracketed pid list.
fn error_names_pid(text: &str, pid: u32) -> bool {
    text.rsplit_once('[')
        .and_then(|(_, rest)| rest.split_once(']'))
        .is_some_and(|(list, _)| {
            list.split(',')
                .any(|item| item.trim().parse::<u32>() == Ok(pid))
        })
}

#[test]
fn teardown_error_names_whole_pids() {
    let text = "processes of the run outlived its orderly teardown and were stopped: [1234]";
    assert!(
        !error_names_pid(text, 123),
        "pid 123 is not named by the list [1234]"
    );
    assert!(error_names_pid(text, 1234), "pid 1234 is named by [1234]");
    let both = "were stopped: [123, 1234]";
    assert!(error_names_pid(both, 1234), "1234 is named in [123, 1234]");
    assert!(error_names_pid(both, 123), "123 is named in [123, 1234]");
}

/// Teardown treats any process left in the run's root as a failure of the run and stops it. A
/// terminal host or worker that survives its orderly stop is the case this guards: the host is
/// found by cwd even when its pid file was never written.
#[test]
fn teardown_fails_and_stops_a_process_left_in_the_run_root() {
    let Some(_url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    let root = daemon.run_root().to_path_buf();
    let stray = Stray(
        Command::new("sleep")
            .arg("600")
            .current_dir(&root)
            .spawn()
            .expect("spawn a stray in the run root"),
    );
    let pid = stray.0.id();
    let result = daemon.teardown();
    assert!(
        matches!(&result, Err(FullDaemonError::Teardown(text)) if error_names_pid(text, pid)),
        "teardown must fail naming the stray {pid}, got {result:?}"
    );
    assert!(!pid_alive(pid), "teardown must stop the stray {pid}");
}

/// A stored worker queue size outside its range refuses the start, naming the key and the
/// range.
#[test]
fn a_worker_queue_size_out_of_range_refuses_the_start() {
    let Some(_) = test_hub() else {
        return;
    };
    let started = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(|context| {
            let operator_key = python_seed(context)?;
            gobby_core::postgres::connect_readwrite_without_grant(context.database_url)
                .map_err(|error| error.to_string())?
                .execute(
                    "INSERT INTO config_store (key, value) VALUES ($1, $2)",
                    &[&"python_worker.queue_capacity", &"65"],
                )
                .map_err(|error| error.to_string())?;
            Ok(operator_key)
        })
        .start();
    match started {
        Err(FullDaemonError::FailedStart {
            reason, teardown, ..
        }) => {
            assert_eq!(teardown, None, "the failed start's teardown must complete");
            assert!(
                reason.contains(
                    "Invalid worker setting python_worker.queue_capacity: \
                     use a whole number from 1 to 64"
                ),
                "the refusal must name the key and its range; the log lines naming the key: {:?}",
                reason
                    .lines()
                    .filter(|line| line.contains("python_worker.queue_capacity"))
                    .collect::<Vec<_>>()
            );
        }
        Err(other) => panic!("the start must be refused by the queue size, got {other}"),
        Ok(_) => panic!("a queue size of 65 must not start"),
    }
}

/// A start whose readiness never passes tears down the worker it had started, and reports
/// the pids it held. The worker must be running when readiness fails, so the test proves the
/// teardown reached a live worker and not an empty launch.
#[test]
fn failed_start_tears_down_a_running_worker() {
    let Some(_) = test_hub() else {
        return;
    };
    let started = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(python_seed)
        .readiness_path("/api/harness/never-ready")
        .ready_ceiling(Duration::from_secs(30))
        .start();
    match started {
        Err(FullDaemonError::FailedStart {
            daemon_pid,
            worker_pid,
            teardown,
            ..
        }) => {
            assert_eq!(teardown, None, "the failed start's teardown must complete");
            let worker = worker_pid.expect("the worker was running when readiness failed");
            assert!(!pid_alive(daemon_pid), "gdaemon outlived its failed start");
            assert!(!pid_alive(worker), "the worker outlived its failed start");
        }
        Err(other) => panic!("the start must fail at readiness, got {other}"),
        Ok(_) => panic!("a route that never answers 200 must not be ready"),
    }
}

/// The pid, parent pid, process group and command basename of each process, from one `ps` read.
fn process_rows() -> Vec<(u32, u32, u32, String)> {
    let Ok(output) = Command::new("ps")
        .args([
            "-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "comm=",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let pgid = fields.next()?.parse().ok()?;
            let command: Vec<&str> = fields.collect();
            let name = Path::new(&command.join(" "))
                .file_name()?
                .to_str()?
                .to_owned();
            Some((pid, ppid, pgid, name))
        })
        .collect()
}

/// A failed start that loses gdaemon after its worker came up still stops that worker. gdaemon
/// is killed alone, so the worker is reparented and no lookup by parent finds it afterwards: the
/// worker must have been recorded while gdaemon lived.
#[test]
fn failed_start_stops_a_worker_recorded_before_gdaemon_died() {
    // test-quality: allow SLEEP_IN_TEST -- the crash thread polls the process table, and the harness's record of the worker cannot be observed from outside its blocked start call
    let Some(_) = test_hub() else { return };
    let owner = std::process::id();
    let crash = std::thread::spawn(move || -> Option<u32> {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            let rows = process_rows();
            let daemon = rows
                .iter()
                .find(|(_, ppid, _, name)| *ppid == owner && name == "gdaemon")
                .map(|(pid, ..)| *pid);
            if let Some(daemon) = daemon {
                let worker = rows
                    .iter()
                    .find(|(pid, ppid, pgid, name)| {
                        *ppid == daemon && pid == pgid && name.starts_with("python")
                    })
                    .map(|(pid, ..)| *pid);
                if let Some(worker) = worker {
                    // The readiness loop polls every 100 ms: two seconds lets it record the worker.
                    std::thread::sleep(Duration::from_secs(2));
                    let _ = Command::new("kill")
                        .args(["-KILL", &daemon.to_string()])
                        .status();
                    return Some(worker);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    });
    let started = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(python_seed)
        .readiness_path("/api/harness/never-ready")
        .ready_ceiling(Duration::from_secs(120))
        .start();
    let worker = crash
        .join()
        .expect("the crash thread finishes")
        .expect("the worker came up before readiness failed");
    match started {
        Err(FullDaemonError::FailedStart {
            daemon_pid,
            worker_pid,
            teardown,
            ..
        }) => {
            assert_eq!(teardown, None, "the failed start's teardown must complete");
            assert_eq!(
                worker_pid,
                Some(worker),
                "the worker recorded before gdaemon died is the one reported"
            );
            assert!(!pid_alive(daemon_pid), "gdaemon outlived its failed start");
            assert!(!pid_alive(worker), "the worker outlived its failed start");
        }
        Err(other) => panic!("the start must fail at readiness, got {other}"),
        Ok(_) => panic!("gdaemon was killed before readiness, so the start cannot succeed"),
    }
}

/// When the process that owns a daemon dies without teardown, the daemon's groups and the
/// terminal host still stop. The test re-executes this binary as the owner, which starts a
/// daemon, reports its pids, and exits with no Drop and no teardown. The watchdog must then stop
/// all three.
#[test]
fn owner_death_tears_down_the_daemon_groups() {
    use std::os::unix::process::CommandExt;

    // test-quality: allow SLEEP_IN_TEST -- a poll interval inside a deadline loop that waits for other processes to exit
    let Some(_) = test_hub() else {
        return;
    };
    if std::env::var_os(OWNER_CHILD).is_some() {
        let daemon = start_daemon().expect("the owner's daemon starts");
        let host = daemon
            .terminal_host_pid()
            .expect("the owner's daemon started the terminal host");
        println!(
            "PIDS {} {} {}",
            daemon.daemon_pid(),
            daemon.worker_pid().expect("the owner's worker"),
            host
        );
        println!("ROOT {}", daemon.run_root().display());
        // Exit without teardown or Drop: the owner's death is what the watchdog must survive.
        std::process::exit(0);
    }
    let mut unrelated = Stray(
        Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .expect("spawn a process in a separate group"),
    );
    let output = Command::new(std::env::current_exe().expect("this test binary"))
        .arg("owner_death_tears_down_the_daemon_groups")
        .arg("--nocapture")
        .env(OWNER_CHILD, "1")
        .output()
        .expect("run the owner");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let pids: Vec<u32> = stdout
        .lines()
        .find_map(|line| line.strip_prefix("PIDS "))
        .expect("the owner reports its pids")
        .split_whitespace()
        .map(|pid| pid.parse().expect("a pid"))
        .collect();
    let [daemon, worker, host]: [u32; 3] = pids
        .try_into()
        .unwrap_or_else(|pids: Vec<u32>| panic!("three pids expected, got {pids:?}"));
    assert!(
        daemon != 0 && worker != 0 && host != 0,
        "the owner's daemon, worker and terminal host are all reported: {daemon} {worker} {host}"
    );
    let root = stdout
        .lines()
        .find_map(|line| line.strip_prefix("ROOT "))
        .map(PathBuf::from)
        .expect("the owner reports its run root");
    let deadline = Instant::now() + Duration::from_secs(15);
    let groups_live = || {
        process_rows()
            .into_iter()
            .any(|(pid, _, group, _)| [daemon, worker].contains(&group) && pid_alive(pid))
    };
    while ([daemon, worker, host].iter().any(|&pid| pid_alive(pid)) || groups_live())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(100));
    }
    let survivors = processes_in_run(&root, &[daemon, worker, host]);
    let watchdog_log = fs::read_to_string(root.join("watchdog.stderr")).unwrap_or_default();
    // The run root is left by the owner's death, so the test removes it once the check has run.
    let _ = fs::remove_dir_all(&root);
    for (name, pid) in [
        ("gdaemon", daemon),
        ("worker", worker),
        ("gterm host", host),
    ] {
        assert!(
            !pid_alive(pid),
            "the {name} (pid {pid}) outlived its owner: {watchdog_log}"
        );
    }
    assert!(
        survivors.is_empty(),
        "processes of the run outlived its owner: {survivors:?}"
    );
    assert!(
        !groups_live(),
        "the daemon and worker groups must both exit"
    );
    assert!(
        unrelated
            .0
            .try_wait()
            .expect("inspect the unrelated process")
            .is_none(),
        "the watchdog must leave the unrelated group alive"
    );
}

// Unix only: the accepted profile needs the 0600 owner check. The Windows verdicts for these
// profiles are the distinct refusal that guard.rs asserts.
#[cfg(unix)]
#[test]
fn rehearsal_profile_vectors_accept_and_refuse() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("gobby-home");
    let identifier = Some("7000000000000000001");
    let accepted = write_profile(
        dir.path(),
        &home,
        "127.0.0.1",
        REHEARSAL_PORT,
        identifier,
        0o600,
    );
    assert_eq!(verdict(REHEARSAL_URL, Some(&accepted)), "accept:rehearsal");

    let operator = operator_home().expect("the operator home is known");
    let operator_profile = write_profile(
        dir.path(),
        &operator,
        "127.0.0.1",
        REHEARSAL_PORT,
        identifier,
        0o600,
    );
    assert_eq!(verdict(REHEARSAL_URL, Some(&operator_profile)), "refuse:R4");

    let loose = write_profile(
        dir.path(),
        &home,
        "127.0.0.1",
        REHEARSAL_PORT,
        identifier,
        0o644,
    );
    assert_eq!(verdict(REHEARSAL_URL, Some(&loose)), "refuse:R4");

    let named = write_profile(
        dir.path(),
        &home,
        "localhost",
        REHEARSAL_PORT,
        identifier,
        0o600,
    );
    assert_eq!(verdict(REHEARSAL_URL, Some(&named)), "refuse:R4");

    let shared = write_profile(dir.path(), &home, "127.0.0.1", 60892, identifier, 0o600);
    assert_eq!(
        verdict(
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
            Some(&shared)
        ),
        "refuse:R4"
    );

    let unidentified = write_profile(dir.path(), &home, "127.0.0.1", REHEARSAL_PORT, None, 0o600);
    assert_eq!(verdict(REHEARSAL_URL, Some(&unidentified)), "refuse:R4");

    let link = dir.path().join("profile-link.json");
    std::os::unix::fs::symlink(&accepted, &link).expect("symlink the profile");
    assert_eq!(verdict(REHEARSAL_URL, Some(&link)), "refuse:R4");
}

#[test]
fn start_serves_auth_status_and_tears_down() {
    let Some(_url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    let status = get_status(&format!("{}/api/auth/status", daemon.front_door()))
        .expect("the auth status answers");
    assert_eq!(status, 200);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// How long a Rust-mode serve may take to open its first generation.
const ADMISSION_WAIT: Duration = Duration::from_secs(60);

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + ADMISSION_WAIT;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

fn health(daemon: &FullDaemon) -> Option<Value> {
    agent()
        .get(&format!("{}/api/health", daemon.front_door()))
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .call()
        .ok()
        .and_then(|response| response.into_json::<Value>().ok())
}

fn admission(daemon: &FullDaemon) -> Option<Value> {
    health(daemon)?["gdaemon"].get("admission").cloned()
}

/// Whether `/api/health` reports an open generation. Only a Rust-mode serve reports one.
fn admission_open(daemon: &FullDaemon) -> bool {
    admission(daemon).is_some_and(|report| report["state"] == "open")
}

/// The gdaemon binary itself, at its compiled default, serves the Rust runner: its worker shakes
/// hands and the generation's admission opens.
#[test]
fn the_default_serve_opens_admission() {
    let Some(_url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    assert!(
        wait_for(|| admission_open(&daemon)),
        "the default serve opened its generation's admission"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

async fn terminal_ws_frame(
    socket: &mut WebSocketStream<TcpStream>,
    kind: &str,
    request_id: Option<&str>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = socket
                .next()
                .await
                .unwrap_or_else(|| panic!("terminal websocket ended before {kind}"))
                .expect("read from the terminal websocket");
            match message {
                Message::Text(text) => {
                    let frame: Value = serde_json::from_str(&text).expect("a JSON frame");
                    if frame["type"] == kind
                        && request_id.is_none_or(|id| frame["request_id"] == id)
                    {
                        return frame;
                    }
                    assert!(
                        (frame["type"] != "terminal_error" && frame["type"] != "workspace_error")
                            || request_id.is_none_or(|id| frame["request_id"] != id),
                        "terminal websocket returned an error before {kind}: {frame}"
                    );
                }
                Message::Close(close) => {
                    panic!("terminal websocket closed before {kind}: {close:?}")
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} frame arrived on the terminal websocket"))
}

#[test]
fn default_terminal_ws_creates_and_kills_a_web_shell() {
    let url = test_hub().expect("terminal lifecycle proof requires the isolated test hub");
    let daemon = start_daemon().expect("the full daemon starts");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let worker_pid = daemon.current_worker_pid().expect("the worker is running");
    assert!(pid_alive(worker_pid), "the worker is alive before create");
    let host_pid = daemon
        .terminal_host_pid()
        .expect("the detached host started");
    assert!(
        pid_alive(host_pid),
        "the detached host is alive before create"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the websocket runtime starts");
    let shell_pid = runtime.block_on(async {
        let address = daemon.front_door().replace("http://", "");
        let mut request = format!("ws://{address}/ws")
            .into_client_request()
            .expect("a websocket request");
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", daemon.operator_key())
                .parse()
                .expect("the operator key is a header value"),
        );
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), async {
            let stream = TcpStream::connect(&address).await?;
            tokio_tungstenite::client_async(request, stream).await
        })
        .await
        .expect("the terminal websocket answers")
        .expect("the websocket upgrades");
        terminal_ws_frame(&mut socket, "connection_established", None).await;

        let create = json!({
            "type": "terminal_create",
            "request_id": "create",
            "project_id": PROJECT_ID,
            "rows": 24,
            "cols": 80,
            "command": ["/bin/sh"],
        });
        socket.send(Message::Text(create.to_string().into())).await.expect("request a web shell");
        let created = terminal_ws_frame(&mut socket, "terminal_create_result", Some("create")).await;
        if created["success"] != true {
            // Only report fixed markers from the test daemon logs. Raw log lines may contain
            // credentials or request data.
            let logs = daemon.run_root().join("home/logs");
            let markers = ["worker readiness deadline elapsed", "worker start aborted by the generation fence"];
            let mut seen = Vec::new();
            for name in ["errors.log", "daemon_error.log"] {
                if let Ok(log) = fs::read_to_string(logs.join(name)) {
                    seen.extend(markers.iter().copied().filter(|marker| {
                        log.lines().rev().take(40).any(|line| line.contains(marker))
                    }).map(|marker| (name, marker)));
                }
            }
            panic!(
                "terminal creation: {created}; admission_open={}, worker_before={worker_pid}, worker_after={:?}, host_alive={}, worker_log_markers={seen:?}",
                admission_open(&daemon), daemon.current_worker_pid(), pid_alive(host_pid),
            );
        }
        assert_eq!(created["backend"], "native");
        let terminal = created["terminal_id"].as_str().expect("the terminal has an ID");
        uuid::Uuid::parse_str(terminal).expect("the terminal has a UUID");

        let locate = json!({
            "type": "terminal_attach",
            "request_id": "locate",
            "terminal_id": terminal,
            "frame_delivery": "direct",
            "encoding": "semantic_frame",
        });
        socket.send(Message::Text(locate.to_string().into())).await.expect("locate the web shell");
        let located = terminal_ws_frame(&mut socket, "terminal_attach_result", Some("locate")).await;
        assert_eq!(located["success"], true, "host lookup: {located}");
        assert_eq!(located["terminal_id"], terminal);
        assert_eq!(located["frame_delivery"], "direct");
        assert!(located["direct"]["host_terminal_id"].as_str().is_some_and(|id| !id.is_empty()));

        let mut config: postgres::Config = url.parse().expect("the isolated hub DSN parses");
        config.dbname(daemon.database_name().expect("the daemon has a test database"));
        let terminal_id = terminal.to_owned();
        let shell_pid = tokio::task::spawn_blocking(move || {
            let row = config
                .connect(postgres::NoTls)
                .expect("connect to the daemon's isolated database")
                .query_one(
                    "SELECT (process->>'pgid')::bigint FROM terminals \
                     WHERE id = $1::text::uuid AND state = 'live' AND ownership = 'gobby'",
                    &[&terminal_id],
                )
                .expect("the terminal has an owned live row");
            u32::try_from(row.get::<_, i64>(0)).expect("the shell has a process group")
        })
        .await
        .expect("the shell lookup finishes");
        assert!(shell_pid > 0 && pid_alive(shell_pid), "the shell is alive");

        let kill = json!({"type": "terminal_kill", "request_id": "kill", "terminal_id": terminal});
        socket.send(Message::Text(kill.to_string().into())).await.expect("kill the web shell");
        let killed = terminal_ws_frame(&mut socket, "terminal_kill_result", Some("kill")).await;
        assert_eq!(killed["success"], true, "terminal kill: {killed}");
        assert_eq!(killed["terminal_id"], terminal);
        socket.close(None).await.expect("close the websocket");
        shell_pid
    });
    assert!(wait_for(|| !pid_alive(shell_pid)), "the web shell exited");
    assert!(pid_alive(host_pid), "the detached host survived the kill");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

#[cfg(unix)]
#[test]
fn default_terminal_ws_proxies_a_detached_hosts_first_frame() {
    let Some(_url) = test_hub() else { return };
    let shell_path = tempfile::tempdir().expect("make the restricted shell search path");
    std::os::unix::fs::symlink("/bin/sh", shell_path.path().join("sh"))
        .expect("make sh available on the restricted search path");
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .seed(python_seed)
        .path_prefix(shell_path.path())
        .backend_script("tests/e2e/restricted_pane_path_bootstrap.py")
        .start()
        .expect("the full daemon starts with a shell search path that omits zsh");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let host_pid = daemon
        .terminal_host_pid()
        .expect("the Python worker started its detached host");
    assert!(pid_alive(host_pid), "the detached terminal host is alive");

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the websocket runtime starts")
        .block_on(async {
            let address = daemon.front_door().replace("http://", "");
            let mut request = format!("ws://{address}/ws")
                .into_client_request()
                .expect("a websocket request");
            request.headers_mut().insert(
                "authorization",
                format!("Bearer {}", daemon.operator_key())
                    .parse()
                    .expect("the operator key is a header value"),
            );
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), async {
                let stream = TcpStream::connect(&address).await?;
                tokio_tungstenite::client_async(request, stream).await
            })
            .await
            .expect("the terminal websocket answers")
            .expect("the websocket upgrades");
            terminal_ws_frame(&mut socket, "connection_established", None).await;

            let control = json!({
                "type": "terminal_create",
                "request_id": "explicit-shell",
                "project_id": PROJECT_ID,
                "rows": 24,
                "cols": 80,
                "command": ["/bin/sh"],
            });
            socket
                .send(Message::Text(control.to_string().into()))
                .await
                .expect("request the explicit shell on the same host");
            let control = terminal_ws_frame(
                &mut socket,
                "terminal_create_result",
                Some("explicit-shell"),
            )
            .await;
            assert_eq!(control["success"], true, "explicit shell: {control}");
            assert_eq!(control["backend"], "native");
            assert!(control["terminal_id"].is_string());
            eprintln!("restricted worker PATH: explicit shell reached the detached host");

            socket
                .send(Message::Text(
                    json!({
                        "type": "workspace_op",
                        "op": "workspace.create",
                        "request_id": "workspace",
                        "name": "terminal-ws-fixture",
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("request the fixture workspace");
            let workspace = terminal_ws_frame(&mut socket, "workspace_op", Some("workspace")).await;
            let workspace_id = workspace["result"]["id"]
                .as_str()
                .expect("the fixture workspace has an ID");
            socket
                .send(Message::Text(
                    json!({
                        "type": "workspace_op",
                        "op": "tab.create",
                        "request_id": "tab",
                        "workspace": workspace_id,
                        "project_id": PROJECT_ID,
                        "rows": 24,
                        "cols": 80,
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("request a shell from the detached host");
            let tab = terminal_ws_frame(&mut socket, "workspace_op", Some("tab")).await;
            let terminal = tab["result"]["panes"][0]["terminal_id"]
                .as_str()
                .expect("the shell has an ID");

            for delivery in ["direct", "proxy"] {
                socket
                    .send(Message::Text(
                        json!({
                            "type": "terminal_attach",
                            "request_id": delivery,
                            "terminal_id": terminal,
                            "frame_delivery": delivery,
                            "encoding": "semantic_frame",
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .expect("request the terminal attachment");
                let attached =
                    terminal_ws_frame(&mut socket, "terminal_attach_result", Some(delivery)).await;
                assert_eq!(
                    attached["success"], true,
                    "{delivery} attachment: {attached}"
                );
                assert_eq!(attached["frame_delivery"], delivery);
                if delivery == "proxy" {
                    let frame = terminal_ws_frame(&mut socket, "terminal_frame", None).await;
                    assert_eq!(frame["terminal_id"], terminal);
                    assert_eq!(frame["attachment_id"], attached["attachment_id"]);
                    assert_eq!(frame["encoding"], "bincode-b64");
                    assert!(
                        frame["payload"]
                            .as_str()
                            .is_some_and(|value| !value.is_empty())
                    );
                }
            }
            socket.close(None).await.expect("close the websocket");
        });
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// `GET /api/auth/status` with `key` as the bearer: the status and the `authenticated` field.
fn auth_status_with(daemon: &FullDaemon, key: &str) -> (u16, Value) {
    let url = format!("{}/api/auth/status", daemon.front_door());
    let response = agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .call()
        .unwrap_or_else(|error| panic!("{url} answers: {error}"));
    let status = response.status();
    let body: Value = serde_json::from_str(&response.into_string().expect("the body is text"))
        .expect("the auth status body is JSON");
    (status, body["authenticated"].clone())
}

/// The process groups among `groups` that still have a member, from one `ps` read.
fn live_groups(groups: &[u32]) -> Vec<u32> {
    let mut live: Vec<u32> = process_rows()
        .into_iter()
        .map(|(_, _, pgid, _)| pgid)
        .filter(|pgid| groups.contains(pgid))
        .collect();
    live.sort_unstable();
    live.dedup();
    live
}

/// The members of the process groups among `groups` that run a multiprocessing resource
/// tracker. A hard kill reaches such a tracker before it can unlink its owner's named
/// semaphores, so each one leaks them.
fn resource_trackers_in(groups: &[u32]) -> Vec<u32> {
    process_rows()
        .into_iter()
        .filter(|(_, _, pgid, _)| groups.contains(pgid))
        .map(|(pid, ..)| pid)
        .filter(|&pid| command_line(pid).contains("multiprocessing.resource_tracker"))
        .collect()
}

/// A hard-killed daemon (default gdaemon, Rust mode) relaunches on the same home and run
/// database: the operator key minted before the kill still authenticates, and the worker is new.
/// Before any derivation the daemon owns no resource tracker, so the kill leaks no semaphore.
#[test]
fn a_hard_killed_daemon_relaunches_on_the_same_home_and_database() {
    let Some(_url) = test_hub() else { return };
    let mut daemon = start_daemon().expect("the full daemon starts");
    let key = daemon.operator_key().to_owned();
    assert_eq!(
        auth_status_with(&daemon, &key),
        (200, Value::Bool(true)),
        "the minted key authenticates before the kill"
    );
    let first_daemon = daemon.daemon_pid();
    let first_worker = daemon.worker_pid().expect("readiness recorded the worker");
    assert_eq!(
        resource_trackers_in(&[first_daemon, first_worker]),
        Vec::<u32>::new(),
        "a ready daemon that has derived nothing owns no resource tracker"
    );

    daemon.kill_hard().expect("the hard kill completes");
    assert_eq!(
        live_groups(&[first_daemon, first_worker]),
        Vec::<u32>::new(),
        "both recorded process groups are gone after the hard kill"
    );
    assert!(
        !pid_alive(first_daemon),
        "gdaemon is gone after the hard kill"
    );
    assert!(
        !pid_alive(first_worker),
        "the worker is gone after the hard kill"
    );

    daemon.relaunch().expect("the daemon relaunches");
    assert_eq!(
        auth_status_with(&daemon, &key),
        (200, Value::Bool(true)),
        "the key minted before the kill authenticates after the relaunch: the same database"
    );
    let second_worker = daemon.worker_pid().expect("the relaunch recorded a worker");
    assert_ne!(
        second_worker, first_worker,
        "the relaunched worker is a new pid"
    );
    assert_ne!(
        daemon.daemon_pid(),
        first_daemon,
        "the relaunched gdaemon is a new pid"
    );
    let report = daemon.teardown().expect("teardown after the relaunch");
    assert!(!report.processes_alive_at_drop);
}

/// The worker's command line, as `ps` prints it.
fn command_line(pid: u32) -> String {
    let output = Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .expect("ps runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Choosing the backend script changes only the bootstrap in the backend argv: the start is as
/// today, and the worker runs the chosen script, then `gobby.runner --config <config>`.
#[test]
fn a_chosen_backend_script_replaces_only_the_bootstrap() {
    let Some(_url) = test_hub() else { return };
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script("tests/e2e/readiness_bootstrap.py")
        .seed(python_seed)
        .start()
        .expect("the full daemon starts with the chosen backend script");
    let status = get_status(&format!("{}/api/auth/status", daemon.front_door()))
        .expect("the auth status answers");
    assert_eq!(status, 200);
    let worker = daemon.worker_pid().expect("readiness recorded the worker");
    let argv = command_line(worker);
    let script = argv
        .find("tests/e2e/readiness_bootstrap.py")
        .unwrap_or_else(|| panic!("the worker runs the chosen script: {argv}"));
    let runner = argv
        .find("gobby.runner --config ")
        .unwrap_or_else(|| panic!("the worker runs gobby.runner with its config: {argv}"));
    assert!(
        script < runner,
        "the script comes before the runner module: {argv}"
    );
    assert!(
        argv.trim_end().ends_with("config.yaml"),
        "the config path ends the argv: {argv}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

#[test]
fn teardown_stops_daemon_and_worker_before_the_database_drops() {
    let Some(url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    let daemon_pid = daemon.daemon_pid();
    let worker_pid = daemon.worker_pid().expect("readiness recorded the worker");
    let host_pid = daemon
        .terminal_host_pid()
        .expect("the daemon started the terminal host");
    assert!(
        pid_alive(host_pid),
        "the terminal host runs before teardown"
    );
    let name = daemon.database_name().expect("a run database").to_owned();
    let root = daemon.run_root().to_path_buf();
    let report = daemon.teardown().expect("teardown");
    assert!(
        processes_in_run(&root, &[daemon_pid, worker_pid, host_pid]).is_empty(),
        "no process of the run may survive teardown"
    );
    assert_eq!(
        report.steps,
        [
            TeardownStep::DaemonStopped,
            TeardownStep::WorkerStopped,
            TeardownStep::TerminalHostStopped,
            TeardownStep::DatabaseDropped,
            TeardownStep::HomeRemoved,
        ]
    );
    assert!(
        !report.processes_alive_at_drop,
        "no process may outlive the database drop"
    );
    assert!(!pid_alive(daemon_pid), "gdaemon is gone");
    assert!(!pid_alive(worker_pid), "the worker is gone");
    assert!(!pid_alive(host_pid), "the terminal host is gone");
    assert!(!database_exists(&maintenance_url(&url), &name).expect("probe"));
}

/// What a test records about its daemon before it panics, for the checks after the unwind.
struct PanicRecord {
    daemon_pid: u32,
    worker_pid: Option<u32>,
    database: String,
    host_pid: Option<u32>,
    root: PathBuf,
}

#[test]
fn teardown_runs_from_drop_when_a_test_panics() {
    let Some(url) = test_hub() else { return };
    let mut seen: Option<PanicRecord> = None;
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let daemon = start_daemon().expect("the full daemon starts");
        let name = daemon.database_name().expect("a run database").to_owned();
        seen = Some(PanicRecord {
            daemon_pid: daemon.daemon_pid(),
            worker_pid: daemon.worker_pid(),
            database: name,
            host_pid: daemon.terminal_host_pid(),
            root: daemon.run_root().to_path_buf(),
        });
        panic!("simulated failure after start");
    }));
    assert!(result.is_err(), "the closure panicked");
    let PanicRecord {
        daemon_pid,
        worker_pid,
        database: name,
        host_pid,
        root,
    } = seen.expect("start recorded its processes");
    assert!(!pid_alive(daemon_pid), "gdaemon outlived the panic");
    assert!(
        !worker_pid.is_some_and(pid_alive),
        "the worker outlived the panic"
    );
    let groups: Vec<u32> = [Some(daemon_pid), worker_pid, host_pid]
        .into_iter()
        .flatten()
        .collect();
    assert!(
        processes_in_run(&root, &groups).is_empty(),
        "a process of the run outlived the panic"
    );
    assert!(
        !database_exists(&maintenance_url(&url), &name).expect("probe"),
        "the run database outlived the panic"
    );
}

#[test]
fn database_gone_after_teardown() {
    let Some(url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    let name = daemon.database_name().expect("a run database").to_owned();
    let admin = maintenance_url(&url);
    assert!(
        database_exists(&admin, &name).expect("probe"),
        "the run database exists while running"
    );
    daemon.teardown().expect("teardown");
    assert!(
        !database_exists(&admin, &name).expect("probe"),
        "the run database is gone"
    );
}

#[test]
fn start_sweeps_dead_pid_database() {
    let Some(url) = test_hub() else { return };
    let admin = maintenance_url(&url);
    // This test binary, asked for its help text, exits at once on every platform.
    let mut child = Command::new(std::env::current_exe().expect("this test binary"))
        .arg("--help")
        .spawn()
        .expect("spawn a short-lived child");
    let dead = child.id();
    child.wait().expect("reap the child");
    let planted = format!("gobby_harness_{dead}_0123456789ab");
    // Any concurrent harness start on the shared hub may sweep the planted database before this
    // start does, so only its absence after start is asserted.
    create_database(&admin, &planted).expect("plant a dead pid's database");
    let daemon = start_daemon().expect("the full daemon starts");
    daemon.teardown().expect("teardown");
    assert!(
        !database_exists(&admin, &planted).expect("probe"),
        "start removed the dead pid's database"
    );
}

#[test]
fn dormancy_v2_13_cases_replay_unchanged() {
    let Some(_url) = test_hub() else { return };
    let daemon = start_daemon().expect("the full daemon starts");
    // The handshake needs open admission. The disabled code-index group marks receipt of the
    // separate periodic schedule built from the same fixture config as the Python replay.
    assert!(
        wait_for(|| health(&daemon).is_some_and(|body| {
            let report = &body["gdaemon"];
            report["admission"]["state"] == "open"
                && report["periodic"]["withheld"]["code-index-maintenance"] == "withheld:not_built"
        })),
        "the generation did not open admission and publish its periodic schedule"
    );
    let manifest = load_manifest();
    let cases = load_all_cases(&manifest);
    let credentials = Credentials {
        operator_key: Some(daemon.operator_key().to_owned()),
        grant_headers: grant_headers(&daemon),
    };
    let client = agent();
    let mut replayed: Vec<&str> = Vec::new();
    let mut differences: Vec<String> = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().expect("case name");
        if !DORMANCY_CASES.contains(&name) {
            continue;
        }
        let mut captured = send_case(&client, &daemon.front_door(), case, &credentials)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        if name == "health_ok" {
            // Rust mode adds this object to the recorded health body
            // (docs/contracts/worker-protocol.md, the admission report).
            let added = captured["response"]["body"]
                .as_object_mut()
                .and_then(|body| body.remove("gdaemon"));
            assert_eq!(
                added,
                Some(json!({
                    "admission": {
                        "generation": 1,
                        "state": "open",
                        "failing_slot": null,
                        "incomplete_generations": 0,
                        "opened_worker_live": true,
                    },
                    "degraded": [],
                    "periodic": {
                        "withheld": {
                            "code-index-maintenance": "withheld:not_built",
                            "provider-capability-refresh": "withheld:not_built",
                            "session-kg": "withheld:not_built",
                        },
                        "missing_owners": [],
                    },
                })),
                "the object Rust mode adds to the health body"
            );
        }
        if let Err(difference) = classify_response(case, captured) {
            differences.push(difference);
        }
        replayed.push(name);
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert_eq!(
        replayed, DORMANCY_CASES,
        "the 13 cases replay in manifest order"
    );
    daemon.teardown().expect("teardown");
}

#[cfg(unix)]
mod rust_runner_periodic {
    use super::*;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_daemon::periodic::{SegmentSpec, steps};

    const CRON_STEP: &str = "cron_startup_reconcile";
    const AGED: &str = "gobby_test_0_1_aged_38be174d";
    const OBSERVER: &str = r#"
import json
import os
import sys
from pathlib import Path

import gobby

sys.path.insert(0, str(Path(gobby.__file__).resolve().parents[2]))
from gobby.worker.periodic.runtime import AttemptRunner
from tests.e2e.service_lifecycle_bootstrap import main

home = Path(os.environ["GOBBY_HOME"])
finish = AttemptRunner._finished

def observed(self, state, segment, *args):
    result = finish(self, state, segment, *args)
    with (home / "periodic-results.jsonl").open("a") as log:
        log.write(json.dumps({"group": state.definition.name, **result}) + "\n")
    return result

AttemptRunner._finished = observed
main()
"#;

    fn isolated_hub() -> String {
        test_hub().expect("DATABASE_URL is required for the periodic full-daemon tests")
    }

    fn start_periodic(
        seed: impl FnOnce(&SeedContext<'_>) -> Result<(), String> + 'static,
    ) -> (FullDaemon, tempfile::TempDir) {
        let hub = isolated_hub();
        let script_dir = tempfile::tempdir().expect("observer directory");
        let script = script_dir.path().join("periodic_observer.py");
        fs::write(&script, OBSERVER).expect("write the periodic observer");
        let serve = rust_serve();
        let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
            .environment(move |key| {
                if key == "DATABASE_URL" {
                    Some(hub.clone())
                } else {
                    std::env::var(key).ok()
                }
            })
            .serve_binary(&serve)
            .backend_script(script.to_str().expect("UTF-8 test path"))
            .ready_on_file("recovery-booted")
            .ready_ceiling(ADMISSION_WAIT)
            .seed(move |context| {
                let operator = python_seed(context)?;
                fs::write(context.home.join("periodic-test-dsn"), context.database_url)
                    .map_err(|error| error.to_string())?;
                seed(context)?;
                Ok(operator)
            })
            .start()
            .expect("start the periodic full-daemon fixture");
        (daemon, script_dir)
    }

    fn worker_home(daemon: &FullDaemon) -> PathBuf {
        daemon.run_root().join("home")
    }

    fn test_db(daemon: &FullDaemon) -> postgres::Client {
        let url = fs::read_to_string(worker_home(daemon).join("periodic-test-dsn")).unwrap();
        connect_readwrite_without_grant(&url).expect("connect to the per-run test database")
    }

    fn sweep_seed(context: &SeedContext<'_>, fresh: &str) -> Result<(), String> {
        let mut db = connect_readwrite_without_grant(context.database_url)
            .map_err(|error| error.to_string())?;
        db.batch_execute(&format!("CREATE SCHEMA {AGED}; CREATE SCHEMA {fresh}"))
            .map_err(|error| error.to_string())
    }

    fn schema_exists(db: &mut postgres::Client, name: &str) -> bool {
        db.query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&name],
        )
        .expect("query the seeded schema")
        .get(0)
    }

    #[test]
    fn rust_runner_periodic_rust_steps_match_the_loop_list() {
        let inventory: Value = serde_json::from_str(include_str!(
            "../../../tests/contracts/periodic/loop_list.json"
        ))
        .expect("parse the loop inventory");
        let rows = inventory["groups"].as_array().unwrap();
        let specs = steps::groups();
        assert_eq!(specs.len(), rows.len());
        for spec in specs {
            let row = rows.iter().find(|row| row["group"] == spec.group).unwrap();
            let expected: Vec<_> = row["segments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|segment| {
                    let steps = segment["steps"].as_array().unwrap();
                    let names = steps
                        .iter()
                        .map(|step| step["step"].as_str().unwrap().to_owned());
                    match segment["kind"].as_str().unwrap() {
                        "python" => SegmentSpec::Python {
                            steps: names.collect(),
                        },
                        "native" => SegmentSpec::Native {
                            step: names.into_iter().next().unwrap(),
                            skip_rest_on_error: steps[0]["skip_rest_on_error"].as_bool().unwrap(),
                            error_scope: steps[0]["error_scope"].as_str().unwrap().to_owned(),
                        },
                        kind => panic!("unknown periodic segment kind {kind}"),
                    }
                })
                .collect();
            assert_eq!(spec.segments, expected, "step table for {}", spec.group);
        }
    }

    #[test]
    fn rust_runner_periodic_admits_and_finishes_the_monitor_pass() {
        let (daemon, _observer) = start_periodic(|_| Ok(()));
        assert!(
            wait_for(|| admission_open(&daemon)),
            "the Rust generation opened"
        );
        let results = worker_home(&daemon).join("periodic-results.jsonl");
        assert!(
            wait_for(|| {
                fs::read_to_string(&results)
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .any(|reply| {
                        reply["group"] == "agent-monitor"
                            && reply["segment"] == 2
                            && reply["ok"] == true
                    })
            }),
            "the agent monitor made it through its native segment and finished its final sweep segment"
        );
        assert!(!daemon.teardown().unwrap().processes_alive_at_drop);
    }

    #[test]
    fn rust_runner_periodic_real_cli_drops_only_the_aged_schema() {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let fresh = format!("gobby_test_{}_1_fresh_38be174d", epoch.as_secs());
        let seed_name = fresh.clone();
        let (daemon, _observer) = start_periodic(move |context| sweep_seed(context, &seed_name));
        assert!(
            wait_for(|| admission_open(&daemon)),
            "the generation opened for the sweep"
        );
        let mut db = test_db(&daemon);
        assert!(
            wait_for(|| !schema_exists(&mut db, AGED)),
            "the real sweep CLI dropped the aged schema"
        );
        assert!(
            schema_exists(&mut db, &fresh),
            "the sweep kept the fresh schema"
        );
        drop(db);
        assert!(!daemon.teardown().unwrap().processes_alive_at_drop);
    }

    const JOB: &str = "11900000-0000-4000-8000-000000000001";
    const RUN: &str = "11900000-0000-4000-8000-000000000002";
    const SESSION: &str = "11900000-0000-4000-8000-000000000003";
    const TERMINAL: &str = "11900000-0000-4000-8000-000000000004";
    const CANDIDATE: &str = "11900000-0000-4000-8000-000000000005";
    const MANUAL_JOB: &str = "11900000-0000-4000-8000-000000000006";

    fn seed_cron(db: &mut postgres::Client) {
        db.batch_execute(&format!(
            "INSERT INTO cron_jobs
                (id, project_id, name, schedule_type, interval_seconds, action_type,
                 action_config, enabled, next_run_at)
             VALUES
                ('{JOB}', '{PROJECT_ID}', 'synthetic restart', 'interval', 3600,
                 'agent_spawn', '{{}}', true, now() + interval '1 day'),
                ('{MANUAL_JOB}', '{PROJECT_ID}', 'synthetic manual', 'interval', 3600,
                 'handler', '{{\"handler\": \"synthetic.manual\"}}', true, now() + interval '1 day');
             INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, started_at, status)
             VALUES ('{RUN}', '{JOB}', '{MACHINE_ID}', now(), now(), 'running');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{SESSION}', 'cron-{JOB}-{RUN}-agent-spawn', '{MACHINE_ID}',
                     'cron', '{PROJECT_ID}', 'active');
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'pending', 'synthetic-spawn',
                     '{MACHINE_ID}', '{PROJECT_ID}');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                                     terminal_id)
             VALUES ('{CANDIDATE}', '{MACHINE_ID}', '{SESSION}', 'claude', 'synthetic prompt',
                     'running', '{TERMINAL}');"
        ))
        .expect("seed the cron run with its unique candidate");
    }

    fn manual_cron(daemon: &FullDaemon) -> (u16, Value) {
        post_json(
            &format!("{}/api/cron/jobs/{MANUAL_JOB}/run", daemon.front_door()),
            Some(daemon.operator_key()),
            &json!({}),
        )
        .expect("the manual cron request answered")
    }

    #[test]
    fn rust_runner_periodic_cron_links_a_spawn_and_opens_manual_admission() {
        let (daemon, _observer) = start_periodic(|context| {
            let directives = json!({"hold": {"step": CRON_STEP}});
            fs::write(
                context.home.join("service-lifecycle.json"),
                directives.to_string(),
            )
            .map_err(|error| error.to_string())
        });
        let home = worker_home(&daemon);
        let held = home.join(format!("service-held-1-{CRON_STEP}"));
        assert!(
            wait_for(|| held.exists()),
            "the order parked before cron reconciliation"
        );
        let mut db = test_db(&daemon);
        seed_cron(&mut db);
        let count = |db: &mut postgres::Client| -> i64 {
            db.query_one("SELECT count(*) FROM cron_runs", &[])
                .unwrap()
                .get(0)
        };
        let before = count(&mut db);
        let refused = manual_cron(&daemon);
        let after = count(&mut db);
        fs::write(home.join(format!("service-release-1-{CRON_STEP}")), "")
            .expect("release the parked order");
        assert_eq!(refused.0, 503, "manual request while parked: {refused:?}");
        let sealed = &refused.1["backend"]["admission"];
        assert_eq!(sealed["state"], "sealed", "{refused:?}");
        let generation = sealed["generation"].as_u64().expect("sealed generation");
        assert_eq!(after, before, "refused manual request wrote no cron row");
        assert!(
            wait_for(|| admission_open(&daemon)),
            "admission opened after release"
        );
        let opened = admission(&daemon).expect("open admission report");
        assert_eq!(opened["state"], "open", "{opened}");
        assert_eq!(opened["generation"], json!(generation), "{opened}");
        let response = manual_cron(&daemon);
        assert_eq!(response.0, 200, "the manual run is admitted: {response:?}");
        assert_eq!(response.1["run"]["cron_job_id"], MANUAL_JOB);
        let linked: Option<String> = db
            .query_one(
                &format!("SELECT agent_run_id::text FROM cron_runs WHERE id = '{RUN}'"),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            linked.as_deref(),
            Some(CANDIDATE),
            "startup linked the verified spawn"
        );
        drop(db);
        assert!(!daemon.teardown().unwrap().processes_alive_at_drop);
    }
}
