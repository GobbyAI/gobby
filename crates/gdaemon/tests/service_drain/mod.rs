//! A worker drain on the full daemon: `gobby stop` and `gobby restart`, a SIGTERM before READY
//! and during a start op, and a shutdown marker written after the stop's SIGTERM.
//!
//! The Rust leg serves `examples/rust_runner_serve_fixture` (Rust mode) with the real Python
//! worker; the Python leg is the real gdaemon at its default. Both run the recovery park
//! bootstrap, whose `drain` directive records the worker's signal, shutdown entry, clean exit and
//! channel frames, and parks one drain point. Rows are seeded and read back through
//! `tests/e2e/recovery_seed.py`. Tests print the skip line and return when `DATABASE_URL` is
//! unset.

mod before_ready;
mod late_marker;
mod python_mode;
mod start_op;
mod stop_restart;
mod streaming;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::{
    FullDaemon, SeedContext, checkout_python, test_hub_url_or_skip,
};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const BOOTSTRAP: &str = "tests/e2e/recovery_park_bootstrap.py";
const SEED_SCRIPT: &str = "tests/e2e/recovery_seed.py";
/// The files the park bootstrap and the seed write in the daemon's home.
const BOOTED: &str = "recovery-booted";
const BOOTS: &str = "recovery-boots.jsonl";
const PARK: &str = "recovery-park.json";
const PARKED: &str = "recovery-parked";
const RELEASE: &str = "recovery-release";
const DRAIN_LOG: &str = "recovery-drain.jsonl";
const FRAMES: &str = "recovery-frames.jsonl";
const CASE_FILE: &str = "recovery-case.json";
/// How long a boot may take to open, and a park to be reached.
const OPEN_WAIT: Duration = Duration::from_secs(240);
const PARK_WAIT: Duration = Duration::from_secs(120);
/// gdaemon's drain holds the worker's group for its whole `drain_timeout` (17 s) before it reaps,
/// so a stop ends well inside this.
const EXIT_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Python,
    Rust,
}

impl Leg {
    fn name(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }
}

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
}

#[derive(Default)]
struct Seeded {
    database_url: String,
    session_ids: Value,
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

fn run_seed(command: &str, database_url: &str, home: &Path, leg: Leg) -> Result<Value, String> {
    let output = python_command(&Path::new(REPO_ROOT).join(SEED_SCRIPT), home)
        .arg(command)
        .arg("--database-url")
        .arg(database_url)
        .arg("--home")
        .arg(home)
        .arg("--case")
        .arg(home.join(CASE_FILE))
        .arg("--leg")
        .arg(leg.name())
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

/// Seeds `case`, then starts the daemon on `leg` with the park bootstrap. The start returns when
/// the first worker booted, which is before its handshake.
fn start(case: &Value, leg: Leg) -> Result<Drain, String> {
    let seeded = Arc::new(Mutex::new(Seeded::default()));
    let slot = Arc::clone(&seeded);
    let written = case.clone();
    let mut builder = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .seed(move |context: &SeedContext<'_>| {
            let key = python_seed(context)?;
            std::fs::write(context.home.join(CASE_FILE), written.to_string())
                .map_err(|error| format!("write the case: {error}"))?;
            let output = run_seed("seed", context.database_url, context.home, leg)?;
            let mut seeded = slot.lock().map_err(|_| "the seed slot is poisoned")?;
            seeded.database_url = context.database_url.to_owned();
            seeded.session_ids = output["session_ids"].clone();
            Ok(key)
        });
    if leg == Leg::Rust {
        builder = builder.serve_binary(&rust_serve());
    }
    let daemon = builder
        .start()
        .map_err(|error| format!("the daemon starts: {error}"))?;
    let home = daemon.home().join("home");
    let seeded = seeded.lock().map_err(|_| "the seed slot is poisoned")?;
    Ok(Drain {
        daemon,
        home,
        database_url: seeded.database_url.clone(),
        session_ids: seeded.session_ids.clone(),
    })
}

impl Drain {
    /// The snapshot of the case's tables, read through the seed script.
    fn snapshot(&self, leg: Leg) -> Result<Value, String> {
        run_seed("snapshot", &self.database_url, &self.home, leg)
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

    /// Waits until the recovery order ended: on the Rust leg also until admission is open.
    fn wait_served(&self, leg: Leg) -> Result<(), String> {
        let served = wait_until(OPEN_WAIT, || {
            self.row_pending() == Some(false)
                && (leg == Leg::Python || self.admission().as_deref() == Some("open"))
        });
        if served {
            Ok(())
        } else {
            Err(format!(
                "the {} leg served within {OPEN_WAIT:?}: row pending {:?}, admission {:?}{}",
                leg.name(),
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

    /// The gobby CLI against this daemon's home.
    fn cli(&self, args: &[&str]) -> Result<Output, String> {
        gobby_cli(&self.home, args)
    }

    /// The admission generation `gdaemon.admission` reports.
    fn generation(&self) -> Option<u64> {
        self.health()?["gdaemon"]["admission"]["generation"].as_u64()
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
/// tree is deliberate.
fn gobby_cli(home: &Path, args: &[&str]) -> Result<Output, String> {
    let repo = Path::new(REPO_ROOT);
    Command::new(checkout_python(repo))
        .args(["-m", "gobby.cli"])
        .args(args)
        .current_dir(repo)
        .env_clear()
        .env("PATH", cli_path())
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
fn node_dir() -> Option<PathBuf> {
    let output = Command::new("/usr/bin/which").arg("node").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let found = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    found.parent().map(Path::to_path_buf)
}

/// The CLI's PATH: the host's node, for the restart proof's sandbox check; the directory of the
/// gdaemon under test, the schema authority the proof's schema plan and preflight run; then the
/// fixed system directories.
fn cli_path() -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(node) = node_dir() {
        dirs.push(node.display().to_string());
    }
    if let Some(gdaemon) = Path::new(GDAEMON).parent() {
        dirs.push(gdaemon.display().to_string());
    }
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

/// Asserts no failure was collected, printing every one.
fn assert_clean(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
