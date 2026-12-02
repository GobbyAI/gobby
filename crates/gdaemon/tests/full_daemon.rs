//! Full-daemon harness tests: this checkout's gdaemon
//! and Python worker on a per-run database of the isolated test hub. Database-backed tests print
//! the skip line and return when `DATABASE_URL` is unset.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use gobby_core::grant::{encode_grant_header, parse_grant_json};
use gobby_test_support::corpus_v2::{load_all_cases, load_manifest, read_json};
use gobby_test_support::database::{create_database, database_exists};
use gobby_test_support::full_daemon::{
    FullDaemon, FullDaemonError, SeedContext, TeardownStep, pid_alive, processes_in_run,
    test_hub_url_or_skip,
};
use gobby_test_support::http_sender::{
    Credentials, agent, classify_response, get_status, post_json, send_case,
};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, maintenance_url, operator_home};
use serde_json::{Value, json};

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

/// The test hub URL from the process environment, or `None` after printing the skip line.
fn test_hub() -> Option<String> {
    test_hub_url_or_skip(&|name| std::env::var(name).ok())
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
fn grant_headers(daemon: &FullDaemon) -> Vec<(String, String)> {
    let body = json!({"machine_id": MACHINE_ID, "project_id": PROJECT_ID});
    let url = format!("{}/api/runtime/handshake", daemon.front_door());
    let (status, payload) =
        post_json(&url, Some(daemon.operator_key()), &body).expect("the handshake answers");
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
fn unset_database_url_prints_the_skip_line_and_returns() {
    assert_eq!(test_hub_url_or_skip(&|_| None), None);
    assert_eq!(
        gobby_test_support::full_daemon::SKIP_LINE,
        "skipped: DATABASE_URL is unset (P0-HARNESS needs the isolated test hub)"
    );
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
    while [daemon, worker, host].iter().any(|&pid| pid_alive(pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let survivors = processes_in_run(&root, &[daemon, worker, host]);
    // The run root is left by the owner's death, so the test removes it once the check has run.
    let _ = fs::remove_dir_all(&root);
    for (name, pid) in [
        ("gdaemon", daemon),
        ("worker", worker),
        ("gterm host", host),
    ] {
        assert!(!pid_alive(pid), "the {name} (pid {pid}) outlived its owner");
    }
    assert!(
        survivors.is_empty(),
        "processes of the run outlived its owner: {survivors:?}"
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

/// A hard-killed daemon (default gdaemon, Python mode) relaunches on the same home and run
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
    let manifest = load_manifest();
    let cases = load_all_cases(&manifest);
    let credentials = Credentials {
        operator_key: Some(daemon.operator_key().to_owned()),
        grant_headers: grant_headers(&daemon),
    };
    let client = agent();
    let mut replayed: Vec<&str> = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().expect("case name");
        if !DORMANCY_CASES.contains(&name) {
            continue;
        }
        let captured = send_case(&client, &daemon.front_door(), case, &credentials)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        classify_response(case, captured).unwrap_or_else(|diff| panic!("{diff}"));
        replayed.push(name);
    }
    assert_eq!(
        replayed, DORMANCY_CASES,
        "the 13 cases replay in manifest order"
    );
    daemon.teardown().expect("teardown");
}

/// The v3 admin lifecycle recordings (tests/contracts/v3), read by name.
const V3_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3");
/// The admin refusals whose credential needs no recorder fixture, each row with each credential.
const ADMIN_REFUSALS: [&str; 10] = [
    "admin_admission_no_credential_lease",
    "admin_admission_no_credential_restart",
    "admin_admission_no_credential_shutdown",
    "admin_admission_wrong_break_glass_lease",
    "admin_admission_wrong_break_glass_restart",
    "admin_admission_wrong_break_glass_shutdown",
    "admin_admission_selector_with_key_lease",
    "admin_admission_selector_with_key_restart",
    "admin_admission_selector_with_key_shutdown",
    "admin_shutdown_bad_bool",
];
/// The recorder's wrong break-glass value: well formed, not the run's
/// (tests/contracts/recorder_admin.py, `WRONG_BREAK_GLASS`).
const WRONG_BREAK_GLASS: &str = "corpus-wrong-break-glass-value-000000000000";
/// The marker Python's admin routes write beside the active one and never consume
/// (tests/contracts/recorder_admin.py, the `shutdown_marker` channel).
const SOURCE_MARKER: &str = "home/shutdown_source.json";
/// gdaemon's routed log under the test home; the worker's Python log lines land there too.
const DAEMON_LOG: &str = "home/logs/daemon.log";
/// Lines only gdaemon's native admin rows write: the stop driver's phases and the Rust-mode
/// start proof's end.
const NATIVE_LINES: [&str; 2] = ["stop phase ", "start proof finished"];

/// Sends the recorded admin case `name` to `daemon` and checks its answer against the
/// recording. The v3 recipes map onto the v2 sender's: `api_key` is the operator key, and
/// `break_glass_wrong` sends the recorder's wrong value.
fn replay_admin(daemon: &FullDaemon, name: &str) -> Value {
    let mut case = read_json(&Path::new(V3_DIR).join(format!("{name}.json")));
    match case["credential"].as_str() {
        Some("api_key") => case["credential"] = json!("operator"),
        Some("break_glass_wrong") => {
            case["credential"] = json!("none");
            case["request"]["headers"][gobby_core::break_glass::HEADER] = json!(WRONG_BREAK_GLASS);
        }
        _ => {}
    }
    let credentials = Credentials {
        operator_key: Some(daemon.operator_key().to_owned()),
        grant_headers: Vec::new(),
    };
    let captured = send_case(&agent(), &daemon.front_door(), &case, &credentials)
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    classify_response(&case, captured).unwrap_or_else(|diff| panic!("{diff}"));
    case
}

/// The source marker Python's route wrote for an accepted request: its recorded source and
/// intent, sent by `worker`. A native row stamps gdaemon's own pid instead.
fn assert_python_marker(daemon: &FullDaemon, case: &Value, worker: u32) {
    let marker = read_json(&daemon.home().join(SOURCE_MARKER));
    let recorded = &case["side_effects"][0]["recorded"][0];
    let name = &case["name"];
    assert_eq!(marker["source"], recorded["source"], "{name}: {marker}");
    assert_eq!(marker["intent"], recorded["intent"], "{name}: {marker}");
    assert_eq!(
        marker["sender_pid"],
        json!(worker),
        "{name}: Python's worker wrote {marker}"
    );
    assert_ne!(marker["sender_pid"], json!(daemon.daemon_pid()), "{name}");
}

/// No line of gdaemon's log came from a native admin row.
fn assert_no_native_lines(daemon: &FullDaemon) {
    let log = fs::read_to_string(daemon.home().join(DAEMON_LOG)).expect("the daemon log");
    for line in log.lines() {
        assert!(
            !NATIVE_LINES.iter().any(|native| line.contains(native)),
            "a native admin row ran on code defaults: {line}"
        );
    }
}

/// Waits up to `ceiling` for gdaemon's worker to be replaced by a new one.
fn replaced_worker(daemon: &FullDaemon, old: u32, ceiling: Duration) -> Option<u32> {
    let deadline = Instant::now() + ceiling;
    while Instant::now() < deadline {
        match daemon.current_worker_pid() {
            Some(pid) if pid != old => return Some(pid),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    None
}

/// R6 dormancy (plan 5.5 as gobby#22918 ruled it): on code defaults the shutdown and lease
/// handoff rows reach Python. The refusals match their recordings and write no marker; the
/// accepted shutdown and handoff answer as recorded, with the source marker Python's own
/// route wrote. Each accepted request stops its daemon, so each has a daemon of its own.
#[test]
fn dormancy_admin_lifecycle_rows_reach_python() {
    let Some(_url) = test_hub() else { return };
    let mut daemon = start_daemon().expect("the full daemon starts");
    for name in ADMIN_REFUSALS {
        replay_admin(&daemon, name);
        assert!(
            !daemon.home().join(SOURCE_MARKER).exists(),
            "{name} wrote no marker"
        );
    }
    let worker = daemon.worker_pid().expect("readiness recorded the worker");
    let case = replay_admin(&daemon, "admin_shutdown_ok");
    assert_python_marker(&daemon, &case, worker);
    daemon
        .wait_exit(Duration::from_secs(60))
        .expect("wait for gdaemon")
        .expect("Python's shutdown stops gdaemon");
    assert_no_native_lines(&daemon);
    daemon.teardown().expect("teardown");

    let mut daemon = start_daemon().expect("the full daemon starts");
    let worker = daemon.worker_pid().expect("readiness recorded the worker");
    let case = replay_admin(&daemon, "admin_lease_handoff_accepted");
    assert_python_marker(&daemon, &case, worker);
    daemon
        .wait_exit(Duration::from_secs(60))
        .expect("wait for gdaemon")
        .expect("Python's handoff stops gdaemon");
    assert_no_native_lines(&daemon);
    daemon.teardown().expect("teardown");
}

/// R6 dormancy for the restart row: on code defaults Python's route answers the restart as
/// recorded, logs its own request line and writes its marker, and gdaemon respawns the worker.
/// The restart's start proof checks the installed set and runs the sandbox preflight, so the
/// daemon runs from the drain tests' stamped native bin directory rather than the unstamped
/// build directory, with the host's Node.js on its PATH.
#[test]
fn dormancy_admin_restart_reaches_python() {
    let Some(_url) = test_hub() else { return };
    let bin = crate::service_drain::NativeBin::create().expect("the stamped native bin");
    let node = crate::service_drain::node_dir().expect("the host's Node.js");
    let daemon = FullDaemon::builder(&bin.gdaemon(), Path::new(REPO_ROOT))
        .path_prefix(&node)
        .seed(python_seed)
        .start()
        .expect("the full daemon starts");
    let worker = daemon.worker_pid().expect("readiness recorded the worker");
    let case = replay_admin(&daemon, "admin_restart_ok");
    assert_python_marker(&daemon, &case, worker);
    assert!(
        replaced_worker(&daemon, worker, Duration::from_secs(120)).is_some(),
        "gdaemon respawned the worker"
    );
    let log = fs::read_to_string(daemon.home().join(DAEMON_LOG)).expect("the daemon log");
    assert!(
        log.contains("Backend restart requested via HTTP endpoint"),
        "Python's restart route logged the request"
    );
    assert_no_native_lines(&daemon);
    daemon.teardown().expect("teardown");
}

/// R6 dormancy for the drain (DR6-11): on code defaults gdaemon's stop keeps Python mode's
/// whole 17 s drain sleep, then kills a worker that ignores SIGTERM. SIGHUP's default
/// disposition is `service_drain::sighup::python_mode_does_not_register_sighup`.
#[test]
fn python_mode_drain_unchanged() {
    let Some(_url) = test_hub() else { return };
    let mut daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script("tests/e2e/term_ignoring_bootstrap.py")
        .seed(python_seed)
        .start()
        .expect("the full daemon starts with a SIGTERM-ignoring worker");
    let worker = daemon.worker_pid().expect("readiness recorded the worker");
    let asked = Instant::now();
    daemon.request_stop().expect("SIGTERM to gdaemon");
    daemon
        .wait_exit(Duration::from_secs(60))
        .expect("wait for gdaemon")
        .expect("gdaemon exits after its drain");
    let elapsed = asked.elapsed();
    assert!(
        elapsed >= Duration::from_secs(17),
        "the drain kept its whole 17 s sleep: {elapsed:?}"
    );
    assert!(!pid_alive(worker), "the worker is gone");
    let log = fs::read_to_string(daemon.home().join(DAEMON_LOG)).expect("the daemon log");
    let pid = format!("pid={worker} ");
    let drained = log
        .lines()
        .find(|line| line.contains("stop drain: worker drained") && line.contains(&pid))
        .unwrap_or_else(|| panic!("gdaemon logged the drain of worker {worker}"));
    assert!(drained.contains("signal=Some(9)"), "{drained}");
    assert!(drained.contains("leader_killed=true"), "{drained}");
    assert_no_native_lines(&daemon);
    daemon.teardown().expect("teardown");
}
