//! A Rust-mode serve runs the worker start list over the genuine runner, and the front door's
//! per-generation admission gates every write until the generation opens.
//!
//! The full-daemon harness serves with `examples/rust_runner_serve_fixture`. The backend script is
//! `tests/e2e/service_lifecycle_bootstrap.py`, which steers and records the start ops and then
//! runs `tests/e2e/recovery_park_bootstrap.py` and the genuine runner. Tests fail when
//! `DATABASE_URL` is unset.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use gobby_core::bootstrap::RouteBackend;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext, required_test_hub_url};
use gobby_test_support::http_sender::{agent, post_json};
use serde_json::{Value, json};

use super::common::barrier_fault::{FenceLatch, spoil_fence, spoiled_fence_failures};
use super::common::rust_serve;
use super::full_daemon::python_seed;

mod auth;
mod census;
mod cron_gate;
mod cron_mcp;
mod cron_output;
mod listener;
mod native_drain;
mod native_endpoint_health;
mod native_ws;
mod serving;
mod wakes;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const BOOTSTRAP: &str = "tests/e2e/service_lifecycle_bootstrap.py";
const CLI_SCRIPT: &str = "tests/e2e/service_lifecycle_cli.py";
const WAKE_SEED: &str = "tests/e2e/service_wake_seed.py";
/// The run database's URL, written into the home for the wake seed script.
const DATABASE_URL_FILE: &str = "service-database-url";
/// The ids of the run and the envelope that every barrier drain leaves unresolved.
const UNRESOLVED: &str = "service-unresolved-run.json";
/// The first recovery step a worker owns after the native classification, which seals admission.
const SESSION_STEP: &str = "restart_session_reconciliation";
/// The file the park bootstrap writes at each worker's process entry.
const BOOTED: &str = "recovery-booted";
/// One line per worker the supervisor spawned.
const BOOTS: &str = "recovery-boots.jsonl";
const PARK: &str = "recovery-park.json";
/// The failed steps the readiness op was called with.
const READY: &str = "recovery-ready.json";
const DIRECTIVES: &str = "service-lifecycle.json";
/// One line per start op that returned.
const OPS: &str = "service-ops.jsonl";
/// One line per lifespan monitor pass.
const MONITOR_PASSES: &str = "service-monitor-passes.jsonl";
/// One line per request the CLI wrapper observed, and one per signal stop it took.
const CLI_LOG: &str = "service-cli.jsonl";
/// The harness's readiness ceiling: a case whose generation never opens waits all of it.
const WAIT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(100);
/// A path no route serves, so a write to it changes nothing once it is forwarded.
const PROBE_WRITE: &str = "/api/service-lifecycle/probe";
const ROUTE_OVERRIDE: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def route_row(data):
    routes = data.setdefault("front_door", {}).setdefault("routes", {})
    routes["startup_progress"] = "native"
    if sys.argv[2]:
        routes["hooks"] = sys.argv[2]
        if sys.argv[2] != "native":
            routes["memory"] = "proxy"
    if sys.argv[3]:
        routes["terminal_ws"] = "proxy"
    if sys.argv[4]:
        routes["cron"] = "native"


home = Path(sys.argv[1])
if sys.argv[4]:
    # Native cron opens the output root only when the daemon home is private.
    home.chmod(0o700)
update_bootstrap_yaml(home / "bootstrap.yaml", route_row)
"#;

/// Always `Some`: a missing hub panics.
fn test_hub() -> Option<String> {
    Some(required_test_hub_url())
}

fn checkout_python() -> PathBuf {
    gobby_test_support::full_daemon::checkout_python(Path::new(REPO_ROOT))
}

/// What a case writes into the home before launch: the bootstrap's directives and the park
/// bootstrap's directive.
#[derive(Default)]
struct Case {
    directives: Value,
    park: Value,
    /// Commands of the wake seed script, each run against the home before launch.
    seed_commands: Vec<Vec<&'static str>>,
    /// Omit the hooks override to exercise the daemon's default backend.
    hooks_backend: Option<RouteBackend>,
    cron_native: bool,
    /// Seeds a run that every barrier drain leaves unresolved and whose fence cannot be recorded,
    /// so the native classification fails until the run is restored.
    spoil_fence: bool,
}

/// Runs `tests/e2e/service_wake_seed.py <command> <home> <args...>` and parses its JSON line.
fn run_wake_seed(python: &Path, home: &Path, command: &[&str]) -> Result<Value, String> {
    let repo = Path::new(REPO_ROOT);
    let (name, args) = command.split_first().ok_or("an empty seed command")?;
    let output = Command::new(python)
        .arg(repo.join(WAKE_SEED))
        .arg(name)
        .arg(home)
        .args(args)
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_E2E_ISOLATED_HOME", home)
        .env("PYTHONPATH", repo.join("src"))
        .output()
        .map_err(|error| format!("run the wake seed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "the wake seed {command:?} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("the wake seed's line: {error}"))
}

/// Seeds a run that every barrier drain leaves unresolved, keeps the seed's answer in
/// [`UNRESOLVED`] and returns the run's id.
fn seed_unresolved_run(context: &SeedContext<'_>) -> Result<String, String> {
    let seeded = run_wake_seed(context.python, context.home, &["unresolved-run"])?;
    std::fs::write(context.home.join(UNRESOLVED), seeded.to_string())
        .map_err(|error| format!("write {UNRESOLVED}: {error}"))?;
    seeded["run_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "the unresolved run has no id".to_owned())
}

/// Seeds an unresolved run and holds its row, so the first native classification waits in its
/// fence update, with admission Pending, until the latch is released.
fn hold_classification(context: &SeedContext<'_>) -> Result<FenceLatch, String> {
    let run = seed_unresolved_run(context)?;
    FenceLatch::hold(context.database_url, &run)
}

/// The id of the run [`seed_unresolved_run`] seeded.
fn unresolved_run(home: &Path) -> String {
    read_json(&home.join(UNRESOLVED))["run_id"]
        .as_str()
        .expect("the unresolved run's id")
        .to_owned()
}

/// Waits until `ended` generations in a row ended incomplete and checks that the spoiled fence,
/// and nothing else, failed each of them.
fn assert_spoiled_generations(daemon: &FullDaemon, ended: usize) {
    let home = home_of(daemon);
    let mut incomplete = 0;
    let reached = wait_until(WAIT, || {
        let block = admission(daemon).unwrap_or(Value::Null);
        incomplete = block["incomplete_generations"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0);
        incomplete >= ended
    });
    assert!(
        reached,
        "{ended} generation(s) ended incomplete: {incomplete}; {BOOTS} holds {} boot(s)",
        boots(&home)
    );
    let run = unresolved_run(&home);
    let failures = spoiled_fence_failures(&home, &database_url(&home), &run, incomplete, || {
        boots(&home)
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Whether the native classification waits on the latched run. The step reads and writes the
/// database only for a drain that timed out, so a waiting fence update proves `timed_out: true`.
fn classification_waits(latch: &mut FenceLatch) -> bool {
    wait_until(WAIT, || latch.waiting().is_some())
}

/// The installed-user seed, the case's files, and the leg's startup-progress route.
fn seed(case: Case) -> impl FnOnce(&SeedContext<'_>) -> Result<String, String> {
    move |context| {
        let key = python_seed(context)?;
        let write = |name: &str, value: &Value| {
            std::fs::write(context.home.join(name), value.to_string())
                .map_err(|error| format!("write {name}: {error}"))
        };
        write(DIRECTIVES, &case.directives)?;
        std::fs::write(context.home.join(DATABASE_URL_FILE), context.database_url)
            .map_err(|error| format!("write {DATABASE_URL_FILE}: {error}"))?;
        if !case.park.is_null() {
            write(PARK, &case.park)?;
        }
        for command in &case.seed_commands {
            run_wake_seed(context.python, context.home, command)?;
        }
        if case.spoil_fence {
            let run = seed_unresolved_run(context)?;
            spoil_fence(context.database_url, &run)?;
        }
        let hooks_backend = case.hooks_backend.map(|backend| match backend {
            RouteBackend::Proxy => "proxy",
            RouteBackend::Native => "native",
            RouteBackend::Compare => "compare",
        });
        let output = Command::new(context.python)
            .arg("-c")
            .arg(ROUTE_OVERRIDE)
            .arg(context.home)
            .arg(hooks_backend.unwrap_or_default())
            .arg(if case.directives["terminal_ws_proxy"] == true {
                "proxy"
            } else {
                ""
            })
            .arg(if case.cron_native { "native" } else { "" })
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

/// Starts the Rust leg with `case`. The start returns once the first worker's process entered.
fn start(case: Case) -> FullDaemon {
    start_seeded(seed(case))
}

fn start_seeded(
    seed: impl FnOnce(&SeedContext<'_>) -> Result<String, String> + 'static,
) -> FullDaemon {
    FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(seed)
        .start()
        .expect("the Rust-mode daemon starts with the service lifecycle bootstrap")
}

/// The daemon's home: the harness root's `home` subdirectory.
fn home_of(daemon: &FullDaemon) -> PathBuf {
    daemon.home().join("home")
}

/// The run database's URL, as the seed wrote it into the home.
fn database_url(home: &Path) -> String {
    std::fs::read_to_string(home.join(DATABASE_URL_FILE))
        .expect("read the fixture's database URL")
        .trim()
        .to_owned()
}

fn json_lines(home: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join(name))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or(Value::Null))
        .collect()
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// The marker a held step writes in the `boot`-th worker, counted from 1.
fn held(home: &Path, boot: usize, step: &str) -> PathBuf {
    home.join(format!("service-held-{boot}-{step}"))
}

/// Releases the step held in the `boot`-th worker.
fn release(home: &Path, boot: usize, step: &str) {
    std::fs::write(home.join(format!("service-release-{boot}-{step}")), "")
        .expect("release the held step");
}

fn boots(home: &Path) -> usize {
    json_lines(home, BOOTS).len()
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

/// An operator `GET`: its status and JSON body, whatever the status; `None` when it did not
/// complete.
fn get(daemon: &FullDaemon, path: &str) -> Option<(u16, Value)> {
    let url = format!("{}{path}", daemon.front_door());
    let result = agent()
        .get(&url)
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .call();
    let response = match result {
        Ok(response) => response,
        Err(error) => error.into_response()?,
    };
    let status = response.status();
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

fn post(daemon: &FullDaemon, path: &str, body: &Value) -> Option<(u16, Value)> {
    let url = format!("{}{path}", daemon.front_door());
    post_json(&url, Some(daemon.operator_key()), body).ok()
}

/// `/api/health`'s `gdaemon.admission` block, from a forwarded or a 503 body.
fn admission(daemon: &FullDaemon) -> Option<Value> {
    let (_, body) = get(daemon, "/api/health")?;
    let block = body["gdaemon"]["admission"].clone();
    (!block.is_null()).then_some(block)
}

fn admission_state(daemon: &FullDaemon) -> Option<String> {
    admission(daemon).and_then(|block| block["state"].as_str().map(str::to_owned))
}

/// Whether the front door refused `answer` at the admission gate: a 503 whose body names the
/// generation's admission.
fn gated(answer: &Option<(u16, Value)>) -> bool {
    answer
        .as_ref()
        .is_some_and(|(status, body)| *status == 503 && !body["backend"]["admission"].is_null())
}

/// The probe write: forwarded once the generation is open, refused at the gate before.
fn probe_write(daemon: &FullDaemon) -> Option<(u16, Value)> {
    post(daemon, PROBE_WRITE, &json!({}))
}

fn wait_open(daemon: &FullDaemon) -> bool {
    wait_until(WAIT, || admission_state(daemon).as_deref() == Some("open"))
}

/// The start ops the workers recorded for `op`.
fn op_records(home: &Path, op: &str) -> Vec<Value> {
    json_lines(home, OPS)
        .into_iter()
        .filter(|record| record["op"] == json!(op))
        .collect()
}

/// Runs the operator CLI wrapper against the daemon's home with `args`. Every child variable is
/// set here; the wrapper refuses a home that is not the harness's.
fn gobby_cli(daemon: &FullDaemon, args: &[&str]) -> std::process::Output {
    let home = home_of(daemon);
    let repo = Path::new(REPO_ROOT);
    let python = checkout_python();
    Command::new(&python)
        .arg(repo.join(CLI_SCRIPT))
        .args(args)
        .current_dir(daemon.home().join("project"))
        .env_clear()
        .env(
            "PATH",
            // The home has no managed bin, so the CLI resolves gdaemon to the binary under test.
            format!(
                "/usr/bin:/bin:/usr/sbin:/sbin:{}:{}",
                python.parent().unwrap_or(&python).display(),
                Path::new(GDAEMON)
                    .parent()
                    .unwrap_or(Path::new(GDAEMON))
                    .display()
            ),
        )
        .env("HOME", &home)
        .env("GOBBY_HOME", &home)
        .env("GOBBY_CONFIG", home.join("config.yaml"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_E2E_ISOLATED_HOME", &home)
        // The checkout under test may be a linked worktree; this home's daemon syncs its
        // templates into the harness database only.
        .env("GOBBY_ALLOW_WORKTREE_DAEMON", "1")
        .env("PYTHONPATH", repo.join("src"))
        .output()
        .expect("run the operator CLI wrapper")
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "exit {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
