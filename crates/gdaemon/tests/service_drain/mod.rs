//! A worker drain on the full daemon: `gobby stop` and `gobby restart`, a SIGTERM before READY
//! and during a start op, and a shutdown marker written after the stop's SIGTERM.
//!
//! The `examples/rust_runner_serve_fixture` starts the Python worker with the recovery park
//! bootstrap. Its `drain` directive records the worker's signal, shutdown
//! entry, clean exit and channel frames, and parks one drain point. Rows are seeded and read back
//! through `tests/e2e/recovery_seed.py`. Tests print the skip line and return when `DATABASE_URL`
//! is unset.

mod before_ready;
mod late_marker;
mod sighup;
mod start_op;
mod stop_entry;
mod stop_phases;
mod stop_restart;
mod streaming;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::{
    FullDaemon, SeedContext, checkout_python, pid_alive, test_hub_url_or_skip,
};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::common::rust_serve;
use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const BOOTSTRAP: &str = "tests/e2e/recovery_park_bootstrap.py";
const SEED_SCRIPT: &str = "tests/e2e/recovery_seed.py";
/// `gobby` with the restart preflight's Docker health check answered healthy: the isolated hub
/// has no managed services, and GOBBY_TEST_PROTECT refuses a real Docker call.
const ISOLATED_CLI: &str = "\
import sys
from unittest.mock import patch

from gobby.cli import cli

with patch('gobby.cli.service_preflight.managed_services_refusal', return_value=None):
    cli(sys.argv[1:], prog_name='gobby')
";
/// The files the park bootstrap and the seed write in the daemon's home.
const BOOTED: &str = "recovery-booted";
const BOOTS: &str = "recovery-boots.jsonl";
const PARK: &str = "recovery-park.json";
const PARKED: &str = "recovery-parked";
const RELEASE: &str = "recovery-release";
const REPLACEMENT_ARM: &str = "recovery-arm-replacement";
const REPLACEMENT_PARKED: &str = "recovery-replacement-parked";
const REPLACEMENT_RELEASE: &str = "recovery-release-replacement";
const REQUESTS: &str = "recovery-requests.jsonl";
const DRAIN_LOG: &str = "recovery-drain.jsonl";
const FRAMES: &str = "recovery-frames.jsonl";
const HOOKS: &str = "recovery-hooks.jsonl";
const CASE_FILE: &str = "recovery-case.json";
/// gdaemon's routed daemon log under the test home, and the info line its stop drain writes
/// once the worker is reaped, with the worker's pid, generation, exit code, signal and whether
/// the leader was killed.
const DAEMON_LOG: &str = "logs/daemon.log";
const DRAINED_MESSAGE: &str = "stop drain: worker drained";
/// How long a boot may take to open, and a park to be reached.
const OPEN_WAIT: Duration = Duration::from_secs(240);
const PARK_WAIT: Duration = Duration::from_secs(120);
/// gdaemon's drain holds the worker's group for its whole `drain_timeout` (17 s) before it reaps,
/// so a stop ends well inside this.
const EXIT_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

fn test_hub() -> Option<String> {
    test_hub_url_or_skip(&|name| std::env::var(name).ok())
}

/// One drain case: a name, the seeded sessions, the snapshot tables and the drain directive.
/// The rest of the corpus case shape the seed reads is empty.
fn case(name: &str, sessions: Value, tables: &[&str], drain: Value) -> Value {
    json!({
        "name": name,
        "point": {"kind": "none", "step": null},
        "seed": {"runs": [], "sessions": sessions, "messages": [], "envelopes": []},
        "tables": tables,
        "drain": drain,
    })
}

/// One live session the daemon's global notices reach.
fn listener() -> Value {
    json!([{
        "label": "listener",
        "status": "active",
        "session_type": "terminal",
        "source": "claude",
        "age_minutes": 0,
        "run": null,
    }])
}

/// A started daemon with the seed's database URL and session ids.
struct Drain {
    daemon: FullDaemon,
    home: PathBuf,
    database_url: String,
    session_ids: Value,
    external_ids: Value,
    machine_id: Value,
    /// Declared last, so the daemon is torn down before its binaries' directory is removed.
    bin: NativeBin,
}

#[derive(Default)]
struct Seeded {
    database_url: String,
    session_ids: Value,
    external_ids: Value,
    machine_id: Value,
}

fn python_command(script: &Path, home: &Path) -> Command {
    let repo = Path::new(REPO_ROOT);
    let mut command = Command::new(checkout_python(repo));
    command
        .arg(script)
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", repo.join("src"));
    command
}

fn run_seed(command: &str, database_url: &str, home: &Path) -> Result<Value, String> {
    let output = python_command(&Path::new(REPO_ROOT).join(SEED_SCRIPT), home)
        .arg(command)
        .arg("--database-url")
        .arg(database_url)
        .arg("--home")
        .arg(home)
        .arg("--case")
        .arg(home.join(CASE_FILE))
        .arg("--leg")
        .arg("rust")
        .output()
        .map_err(|error| format!("run the seed: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "the seed {command} exited with {}:\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let last = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| format!("the seed {command} printed nothing"))?;
    serde_json::from_str(last).map_err(|error| format!("the seed's output: {error}"))
}

/// The managed native binary directory a drain's daemon and CLI use: links to the gdaemon and
/// gterm under test, stamped with that gdaemon's schema identity by the installer's own writer
/// (`stamp_bytes(probe_identity(gdaemon))`, which `promote_workspace_binary_set` writes too). The
/// restart's start proof checks the installed set against that stamp, so nothing depends on a
/// stamp in the shared build directory. The directory is removed when the drain ends.
pub(crate) struct NativeBin {
    dir: PathBuf,
}

impl NativeBin {
    pub(crate) fn create() -> Result<Self, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| format!("the clock: {error}"))?
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("gobby-drain-bin-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("create {}: {error}", dir.display()))?;
        let bin = Self { dir };
        let built = Path::new(GDAEMON);
        for name in ["gdaemon", "gterm"] {
            let source = built.with_file_name(name);
            std::os::unix::fs::symlink(&source, bin.dir.join(name))
                .map_err(|error| format!("link {}: {error}", source.display()))?;
        }
        let stamp = "import sys\n\
            from pathlib import Path\n\
            from gobby.install.bin_set_coherence import write_atomic_bytes\n\
            from gobby.storage.schema_identity_pin import probe_identity, stamp_bytes\n\
            from gobby.utils.native_bin import IDENTITY_STAMP_NAME\n\
            bin_dir = Path(sys.argv[1])\n\
            identity = probe_identity(bin_dir / 'gdaemon')\n\
            write_atomic_bytes(bin_dir / IDENTITY_STAMP_NAME, stamp_bytes(identity), mode=0o644)\n";
        let repo = Path::new(REPO_ROOT);
        let output = Command::new(checkout_python(repo))
            .args(["-c", stamp])
            .arg(&bin.dir)
            .current_dir(repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &bin.dir)
            .env("GOBBY_TEST_PROTECT", "1")
            .env("PYTHONPATH", repo.join("src"))
            .output()
            .map_err(|error| format!("stamp the native bin directory: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "stamp the native bin directory: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(bin)
    }

    pub(crate) fn gdaemon(&self) -> PathBuf {
        self.dir.join("gdaemon")
    }
}

impl Drop for NativeBin {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Seeds `case`, then starts the daemon with the park bootstrap. The start returns when
/// the first worker booted, which is before its handshake.
fn start(case: &Value) -> Result<Drain, String> {
    start_seeded(case, |_, _| Ok(()))
}

fn start_seeded(
    case: &Value,
    seed: impl FnOnce(&SeedContext<'_>, &Value) -> Result<(), String> + 'static,
) -> Result<Drain, String> {
    let seeded = Arc::new(Mutex::new(Seeded::default()));
    let slot = Arc::clone(&seeded);
    let written = case.clone();
    let bin = NativeBin::create()?;
    let gdaemon = bin.gdaemon();
    let serve = rust_serve();
    let daemon = FullDaemon::builder(&gdaemon, Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&serve)
        .seed(move |context: &SeedContext<'_>| {
            let key = python_seed(context)?;
            std::fs::write(context.home.join(CASE_FILE), written.to_string())
                .map_err(|error| format!("write the case: {error}"))?;
            let output = run_seed("seed", context.database_url, context.home)?;
            seed(context, &output)?;
            let mut seeded = slot.lock().map_err(|_| "the seed slot is poisoned")?;
            seeded.database_url = context.database_url.to_owned();
            seeded.session_ids = output["session_ids"].clone();
            seeded.external_ids = output["external_ids"].clone();
            seeded.machine_id = output["machine_id"].clone();
            Ok(key)
        })
        .start()
        .map_err(|error| format!("the daemon starts: {error}"))?;
    let home = daemon.home().join("home");
    let seeded = seeded.lock().map_err(|_| "the seed slot is poisoned")?;
    Ok(Drain {
        daemon,
        home,
        database_url: seeded.database_url.clone(),
        session_ids: seeded.session_ids.clone(),
        external_ids: seeded.external_ids.clone(),
        machine_id: seeded.machine_id.clone(),
        bin,
    })
}

impl Drain {
    /// The snapshot of the case's tables, read through the seed script.
    fn snapshot(&self) -> Result<Value, String> {
        run_seed("snapshot", &self.database_url, &self.home)
    }

    /// `/api/health`'s body, whatever its status, or `None` when nothing answered.
    fn health(&self) -> Option<Value> {
        let url = format!("{}/api/health", self.daemon.front_door());
        let response = match agent().get(&url).call() {
            Ok(response) => response,
            Err(error) => error.into_response()?,
        };
        serde_json::from_str(&response.into_string().ok()?).ok()
    }

    /// The admission state `gdaemon.admission` reports, or `None` when the body has none.
    fn admission(&self) -> Option<String> {
        self.health()?["gdaemon"]["admission"]["state"]
            .as_str()
            .map(str::to_owned)
    }

    /// The startup-progress row's `restart_recovery_pending`.
    fn row_pending(&self) -> Option<bool> {
        let url = format!("{}/api/admin/startup-progress", self.daemon.front_door());
        let response = agent()
            .get(&url)
            .set(
                "Authorization",
                &format!("Bearer {}", self.daemon.operator_key()),
            )
            .call()
            .ok()?;
        let body: Value = serde_json::from_str(&response.into_string().ok()?).ok()?;
        body["restart_recovery_pending"].as_bool()
    }

    /// Waits until the recovery order ends and admission opens.
    fn wait_served(&self) -> Result<(), String> {
        let served = wait_until(OPEN_WAIT, || {
            self.row_pending() == Some(false) && self.admission().as_deref() == Some("open")
        });
        if served {
            Ok(())
        } else {
            Err(format!(
                "the daemon did not serve within {OPEN_WAIT:?}: row pending {:?}, admission {:?}{}",
                self.row_pending(),
                self.admission(),
                self.notes()
            ))
        }
    }

    /// Waits for the bootstrap's park.
    fn wait_parked(&self, point: &str) -> Result<(), String> {
        if wait_until(PARK_WAIT, || self.home.join(PARKED).exists()) {
            Ok(())
        } else {
            Err(format!(
                "the worker parked at {point} within {PARK_WAIT:?}{}",
                self.notes()
            ))
        }
    }

    /// Ends a release park: the parked call proceeds.
    fn release(&self) -> Result<(), String> {
        std::fs::write(self.home.join(RELEASE), "release")
            .map_err(|error| format!("write the release: {error}"))
    }

    /// Removes the park directive and the park's files, so the next boot runs unparked.
    fn clear_park(&self) {
        for file in [PARK, PARKED, RELEASE] {
            let _ = std::fs::remove_file(self.home.join(file));
        }
    }

    fn boots(&self) -> usize {
        json_lines(&self.home, BOOTS).len()
    }

    fn drain_events(&self) -> Vec<Value> {
        json_lines(&self.home, DRAIN_LOG)
    }

    fn frames(&self) -> Vec<Value> {
        json_lines(&self.home, FRAMES)
    }

    /// The `key=value` extras of each stop-drain line gdaemon wrote to the daemon log under
    /// the test home for the worker `pid`, one list per line.
    fn drained_lines(&self, pid: u32) -> Vec<Vec<(String, String)>> {
        let log = std::fs::read_to_string(self.home.join(DAEMON_LOG)).unwrap_or_default();
        let pid = pid.to_string();
        log.lines()
            .filter_map(|line| line.split_once(DRAINED_MESSAGE).map(|(_, rest)| rest))
            .map(|rest| {
                rest.split(" | ")
                    .filter_map(|field| field.split_once('='))
                    .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                    .collect::<Vec<_>>()
            })
            .filter(|fields| {
                fields
                    .iter()
                    .any(|(key, value)| key == "pid" && *value == pid)
            })
            .collect()
    }

    /// Checks that gdaemon logged one stop-drain line for `worker`, carrying each of `wanted`.
    fn drained_failures(&self, worker: u32, wanted: &[(&str, &str)]) -> Vec<String> {
        let lines = self.drained_lines(worker);
        let [fields] = lines.as_slice() else {
            return vec![format!(
                "gdaemon logged one \"{DRAINED_MESSAGE}\" line for worker {worker} in \
                 {DAEMON_LOG}: {lines:?}"
            )];
        };
        wanted
            .iter()
            .filter(|(key, value)| {
                !fields
                    .iter()
                    .any(|(have, seen)| have == key && seen == value)
            })
            .map(|(key, value)| {
                format!("the drained worker {worker} logged {key}={value}: {fields:?}")
            })
            .collect()
    }

    /// The drain events of one worker process, in order: `signal`, `shutdown` and `exit`.
    fn events_of(&self, pid: u32) -> Vec<String> {
        self.drain_events()
            .iter()
            .filter(|event| event["pid"] == json!(pid))
            .filter_map(|event| event["event"].as_str().map(str::to_owned))
            .collect()
    }

    /// Asks gdaemon to stop and waits for it to exit.
    fn stop_daemon(&mut self) -> Result<ExitStatus, String> {
        self.daemon
            .request_stop()
            .map_err(|error| format!("request_stop: {error}"))?;
        self.wait_daemon_exit()
    }

    fn wait_daemon_exit(&mut self) -> Result<ExitStatus, String> {
        match self.daemon.wait_exit(EXIT_WAIT) {
            Ok(Some(status)) => Ok(status),
            Ok(None) => Err(format!(
                "gdaemon exited within {EXIT_WAIT:?} of the stop{}",
                self.notes()
            )),
            Err(error) => Err(format!("wait for gdaemon: {error}")),
        }
    }

    /// The admission generation `gdaemon.admission` reports.
    fn generation(&self) -> Option<u64> {
        self.health()?["gdaemon"]["admission"]["generation"].as_u64()
    }

    fn arm_replacement(&self) -> Result<(u32, u64), String> {
        let worker = self
            .daemon
            .current_worker_pid()
            .ok_or("missing first worker")?;
        let generation = self.generation().ok_or("missing first generation")?;
        if self.admission().as_deref() != Some("open") {
            return Err("replacement park requires the first generation to be Open".to_owned());
        }
        std::fs::write(self.home.join(REPLACEMENT_ARM), "")
            .map_err(|error| format!("arm the replacement start_op park: {error}"))?;
        Ok((worker, generation))
    }

    fn wait_replacement(&self, retired: u32, generation: u64) -> Result<u32, String> {
        if !wait_until(Duration::from_secs(120), || {
            self.home.join(REPLACEMENT_PARKED).exists()
        }) {
            return Err("the replacement start_op did not park within 120 seconds".to_owned());
        }
        let replacement = self.daemon.current_worker_pid();
        let state = self.admission();
        let replacement_generation = self.generation();
        match (replacement, replacement_generation) {
            (Some(pid), Some(next))
                if pid != retired
                    && !pid_alive(retired)
                    && next > generation
                    && state.as_deref() == Some("pending") =>
            {
                Ok(pid)
            }
            _ => Err(format!(
                "replacement start_op must hold a new Pending generation after worker exit: \
                 old pid={retired}, old generation={generation}, new pid={replacement:?}, \
                 new generation={replacement_generation:?}, state={state:?}"
            )),
        }
    }

    fn release_replacement(&self) -> Result<(), String> {
        std::fs::write(self.home.join(REPLACEMENT_RELEASE), "")
            .map_err(|error| format!("release the replacement start_op park: {error}"))
    }

    fn worker_posts(&self, worker: u32, path: &str) -> usize {
        json_lines(&self.home, REQUESTS)
            .into_iter()
            .filter(|row| {
                row["pid"] == json!(worker) && row["method"] == "POST" && row["path"] == path
            })
            .count()
    }

    /// The boot, drain and frame records, for a failure message.
    fn notes(&self) -> String {
        format!(
            "\n  boots: {}\n  drain: {:?}\n  frames: {:?}",
            self.boots(),
            self.drain_events(),
            self.frames()
        )
    }

    fn teardown(self) -> Vec<String> {
        match self.daemon.teardown() {
            Ok(report) if report.processes_alive_at_drop => {
                vec!["teardown left processes alive".to_owned()]
            }
            Ok(_) => Vec::new(),
            Err(error) => vec![format!("teardown: {error}")],
        }
    }
}

/// The gobby CLI against the daemon home `home`, with the isolated-home marker that lets it call
/// the daemon's admin routes. Nothing is inherited from the test's environment. The daemon runs
/// on an isolated run database, so the restart's start proof is told a linked-worktree source
/// tree is deliberate. `bin_dir` is the drain's stamped native binary directory, the one the
/// daemon runs from.
fn gobby_cli(home: &Path, bin_dir: &Path, args: &[&str]) -> Result<Output, String> {
    let repo = Path::new(REPO_ROOT);
    Command::new(checkout_python(repo))
        .args(["-c", ISOLATED_CLI])
        .args(args)
        .current_dir(repo)
        .env_clear()
        .env("PATH", cli_path(bin_dir))
        .env("GOBBY_NATIVE_BIN_DIR", bin_dir)
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_CONFIG", home.join("config.yaml"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_E2E_ISOLATED_HOME", home)
        .env("GOBBY_ALLOW_WORKTREE_DAEMON", "1")
        .env("PYTHONPATH", repo.join("src"))
        .output()
        .map_err(|error| format!("run gobby {args:?}: {error}"))
}

/// The directory holding the host's `node`, found on the test's own PATH, or `None`.
pub(crate) fn node_dir() -> Option<PathBuf> {
    let output = Command::new("/usr/bin/which").arg("node").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let found = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    found.parent().map(Path::to_path_buf)
}

/// The CLI's PATH: the host's node, for the restart proof's sandbox check; the stamped directory
/// of the gdaemon under test, the schema authority the proof's schema plan and preflight run;
/// then the fixed system directories.
fn cli_path(bin_dir: &Path) -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(node) = node_dir() {
        dirs.push(node.display().to_string());
    }
    dirs.push(bin_dir.display().to_string());
    dirs.push("/usr/bin:/bin:/usr/sbin:/sbin".to_owned());
    dirs.join(":")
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

fn json_lines(home: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join(name))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or(Value::Null))
        .collect()
}

/// The frames read once the stop had begun.
fn frames_while_stopping(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| frame["stopping"] == json!(true))
        .collect()
}

/// The start ops a worker was sent, in order.
fn start_ops(frames: &[Value], pid: u32) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame["pid"] == json!(pid))
        .filter_map(|frame| frame["op"].as_str())
        .filter(|op| op.starts_with("services.start."))
        .map(str::to_owned)
        .collect()
}

/// One admission sample read while a stop drains: the state `gdaemon.admission` reports and
/// whether the worker still ran when it was read.
#[derive(Debug)]
struct Sample {
    state: Option<String>,
    worker_alive: bool,
}

impl Drain {
    /// Reads admission until gdaemon exits, while the worker drains and after it has exited.
    /// Only answered reads are kept.
    fn sample_until_exit(&mut self, worker: u32) -> Result<Vec<Sample>, String> {
        let deadline = Instant::now() + EXIT_WAIT;
        let mut samples = Vec::new();
        loop {
            // The worker counts as gone once it is reaped: signal 0 still reaches an exited,
            // unreaped process. Liveness is read before the state, so a gone worker's state was
            // read after the reap.
            let worker_alive = i32::try_from(worker).is_ok_and(|pid| {
                // SAFETY: signal 0 only probes whether the pid names a process.
                let probed = unsafe { libc::kill(pid, 0) };
                probed == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            });
            if let Some(health) = self.health() {
                samples.push(Sample {
                    state: health["gdaemon"]["admission"]["state"]
                        .as_str()
                        .map(str::to_owned),
                    worker_alive,
                });
            }
            match self.daemon.wait_exit(POLL) {
                Ok(Some(_)) => return Ok(samples),
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) => {
                    return Err(format!(
                        "gdaemon exited within {EXIT_WAIT:?} of the stop{}",
                        self.notes()
                    ));
                }
                Err(error) => return Err(format!("wait for gdaemon: {error}")),
            }
        }
    }

    /// The Stop hooks the worker's hook manager dispatched, by platform session id.
    fn stop_hooks(&self) -> Vec<Value> {
        json_lines(&self.home, HOOKS)
            .into_iter()
            .filter(|record| record["hook"] == json!("stop"))
            .map(|record| record["session_id"].clone())
            .collect()
    }
}

/// The frame claim an HTTP stop or restart must meet: any frame that reached the stopping worker
/// was answered without running its handler (`worker_unusable`), so it ran no start op. On this
/// path the worker stops itself and gdaemon sends it no signal, so no gdaemon-side event marks
/// when gdaemon observed the stop, and a wall-clock bound from the marker write depends on load;
/// no "no frame after" claim is made here. The SIGTERM cases check that no frame reaches a
/// stopping worker at all.
fn http_stop_frame_failures(frames: &[Value]) -> Vec<String> {
    let mut failures = Vec::new();
    for frame in frames_while_stopping(frames) {
        let answer = frames.iter().find(|answer| {
            answer["answer"] == json!(true)
                && answer["pid"] == frame["pid"]
                && answer["seq"] == frame["seq"]
        });
        if answer.is_none_or(|answer| answer["handled"] != json!(false)) {
            failures.push(format!(
                "a frame that reached the stopping worker is answered worker_unusable and runs \
                 nothing: {frame} answered {answer:?}"
            ));
        }
    }
    failures
}

/// Asserts no failure was collected, printing every one.
fn assert_clean(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
