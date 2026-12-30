//! The stop driver on a real supervisor in Rust mode: the worker phases W0 to W5 of one committed
//! stop, the marker W1 writes before SIGTERM, an exchange in flight at the stop, signal stops,
//! and the generation a stop ends.
//!
//! The child is `tests/fixtures/stop_worker.py`, the periodic fixture worker with a SIGTERM
//! handler that records, in `sigterm.jsonl`, the marker Python's own reader returns at that
//! moment. Each test commits its stop through the supervisor's stop control, as the admin rows
//! do: `begin`, then `hand_off`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt as _;

use super::*;
use crate::lifecycle::backend::MarkerPublish;
use crate::lifecycle::shutdown_intent::{MarkerIntent, MarkerSlot, Published, publish_intent};
use crate::lifecycle::stop::budget;
use crate::lifecycle::stop::control::{MarkerSpec, StopControl, StopIntent, StopRequest};
use crate::lifecycle::worker_ops::WorkerOps;

mod admin_lifecycle;
mod bind_marker;
mod chat_retirement;
mod cut;
mod exchange;
mod exit_close;
mod generation;
mod marker;
mod notices;
mod phase_order;
mod pid_exit;
mod pre_ready;
mod retire;
mod serve_end;
mod signal;
mod teardown;

/// The worker phases' log lines, in order (plan 3.3).
const PHASES: [&str; 6] = [
    "stop phase admission_closed",
    "stop phase marker_written",
    "stop phase worker_terminated",
    "stop phase worker_reaped",
    "stop phase handoff_released",
    "stop phase marker_read",
];

/// A stop that ends the supervisor: the worker phases, then its own teardown, T1 to T3.
const STOPPED_PHASES: [&str; 9] = [
    PHASES[0],
    PHASES[1],
    PHASES[2],
    PHASES[3],
    PHASES[4],
    PHASES[5],
    "stop phase jobs_ended",
    "stop phase lease_released",
    "stop phase handoff_released",
];

/// Python's active marker and its persistent source record, in each test home.
const ACTIVE: &str = "shutdown_intent_active.json";
const SOURCE: &str = "shutdown_source.json";

/// How late after its cause a SIGTERM may reach the fixture's handler: Python's loop wakes from
/// its self-pipe and runs the handler.
const HANDLER_SLACK: Duration = Duration::from_millis(100);

/// One logged event: its target, level, message and when it was logged.
#[derive(Clone, Debug)]
struct Line {
    target: String,
    level: tracing::Level,
    message: String,
    at: std::time::Instant,
}

/// Every event the process logged, from any thread, in order.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let at = std::time::Instant::now();
        let metadata = event.metadata();
        let mut message = Message(String::new());
        event.record(&mut message);
        lock(&self.0).push(Line {
            target: metadata.target().to_owned(),
            level: *metadata.level(),
            message: message.0,
            at,
        });
    }
}

impl Lines {
    /// The lines the driver logs at `gobby.daemon` at `level`.
    fn daemon(&self, level: tracing::Level) -> Vec<Line> {
        lock(&self.0)
            .iter()
            .filter(|line| line.target == "gobby.daemon" && line.level == level)
            .cloned()
            .collect()
    }

    /// The stop phase lines, in the order they were logged.
    fn phases(&self) -> Vec<String> {
        self.daemon(tracing::Level::INFO)
            .into_iter()
            .filter(|line| line.message.starts_with("stop phase "))
            .map(|line| line.message)
            .collect()
    }

    /// The stop phase lines logged at or after `since`, in order.
    fn phases_since(&self, since: std::time::Instant) -> Vec<String> {
        self.daemon(tracing::Level::INFO)
            .into_iter()
            .filter(|line| line.at >= since && line.message.starts_with("stop phase "))
            .map(|line| line.message)
            .collect()
    }

    /// When the first `phase` line was logged.
    fn phase_at(&self, phase: &str) -> Option<std::time::Instant> {
        self.daemon(tracing::Level::INFO)
            .into_iter()
            .find(|line| line.message == phase)
            .map(|line| line.at)
    }

    /// The warn lines that start with `prefix`.
    fn warned(&self, prefix: &str) -> Vec<String> {
        self.daemon(tracing::Level::WARN)
            .into_iter()
            .filter(|line| line.message.starts_with(prefix))
            .map(|line| line.message)
            .collect()
    }
}

/// The process's log capture, installed once as the global subscriber, so lines from spawned
/// tasks on any runtime thread are caught. Nextest runs each test in its own process.
fn logs() -> Lines {
    static LINES: std::sync::OnceLock<Lines> = std::sync::OnceLock::new();
    LINES
        .get_or_init(|| {
            let lines = Lines::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::Registry::default().with(lines.clone()),
            )
            .expect("no other global subscriber is installed in this test process");
            lines
        })
        .clone()
}

/// The backend config whose child is the stop fixture worker running `script`.
fn stop_config(home: &Path, script: &Value) -> BackendConfig {
    let mut config = fixture_config(home, script);
    config.command[1] = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stop_worker.py")
        .into_os_string();
    config
}

/// A Rust-mode supervisor over the stop fixture worker, with the free groups' lease.
fn stop_supervisor(home: &Path, script: &Value) -> BackendSupervisor {
    let config = stop_config(home, script);
    let probe = LeaseProbe::new(free_groups());
    BackendSupervisor::with_runner(None, claim(home), config, RunnerMode::Rust)
        .with_recovery(recovery_driver(Vec::new()))
        .with_periodic(probe.builder(), HUB)
}

/// One supervised lifetime: its shutdown watch, as a signal flips it, and when it ended.
struct Lifetime {
    shutdown: watch::Sender<bool>,
    exited: std::sync::OnceLock<std::time::Instant>,
}

impl Lifetime {
    fn new() -> Self {
        Self {
            shutdown: watch::channel(false).0,
            exited: std::sync::OnceLock::new(),
        }
    }

    /// Flips the shutdown watch, as SIGTERM or SIGINT to gdaemon does.
    fn signal(&self) {
        self.shutdown.send_replace(true);
    }

    /// Whether the supervisor's lifetime has returned.
    fn exited(&self) -> bool {
        self.exited_at().is_some()
    }

    /// When the supervisor's lifetime returned, however late the test looks.
    fn exited_at(&self) -> Option<std::time::Instant> {
        self.exited.get().copied()
    }

    /// Polls `probe` until it holds, `ceiling` passes or the lifetime ends; returns whether it
    /// held. A lifetime that ended first does not keep the test waiting.
    async fn wait(&self, ceiling: Duration, mut probe: impl FnMut() -> bool) -> bool {
        wait_until(ceiling, || self.exited() || probe()).await && probe()
    }

    /// Runs the supervisor's lifetime beside `observe`, signals once `observe` returns, and
    /// returns the lifetime's exit with what was observed.
    async fn run<T>(
        &self,
        supervisor: &mut BackendSupervisor,
        observe: impl Future<Output = T>,
    ) -> (anyhow::Result<SupervisorExit>, T) {
        let shutdown = self.shutdown.subscribe();
        let lifetime = async {
            let exit = supervisor.run(shutdown).await;
            self.exited.get_or_init(std::time::Instant::now);
            exit
        };
        let observed = async {
            let value = observe.await;
            self.signal();
            value
        };
        tokio::join!(lifetime, observed)
    }
}

/// When a stop committed: its `t0`, and the wall-clock millisecond the fixture's records use.
#[derive(Clone, Copy)]
struct Committed {
    t0: Instant,
    ms: u64,
}

/// The wall-clock millisecond now, as the fixture stamps it.
fn wall_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch");
    u64::try_from(since.as_millis()).expect("the millisecond fits")
}

/// Reserves and commits `request` as an admin row does.
fn commit(control: &StopControl, request: StopRequest) -> Committed {
    let t0 = Instant::now();
    let ms = wall_ms();
    let reservation = control
        .begin(t0)
        .expect("an idle supervisor's control reserves the stop");
    if reservation.hand_off(request).is_err() {
        panic!("the running supervisor receives the committed stop");
    }
    Committed { t0, ms }
}

/// An HTTP stop's request, with the marker its handler would write.
fn http_request(
    intent: StopIntent,
    drain_terminals: bool,
    source: &'static str,
    marker: MarkerIntent,
    details: Value,
) -> StopRequest {
    let Value::Object(details) = details else {
        panic!("marker details are an object");
    };
    StopRequest {
        intent,
        drain_terminals,
        source,
        marker: Some(MarkerSpec {
            source,
            intent: marker,
            details,
        }),
    }
}

/// A plain HTTP stop.
fn http_stop() -> StopRequest {
    http_request(
        StopIntent::Stop,
        false,
        "http_shutdown",
        MarkerIntent::Stop,
        Value::Object(Map::new()),
    )
}

/// An HTTP restart, with `?terminals=true` when `drain_terminals`.
fn http_restart(drain_terminals: bool) -> StopRequest {
    let details = if drain_terminals {
        json!({ "drain_terminals": true })
    } else {
        json!({})
    };
    http_request(
        StopIntent::Restart,
        drain_terminals,
        "http_restart",
        MarkerIntent::Restart,
        details,
    )
}

/// A stop committed with no marker, as the signal path commits one.
fn signal_request() -> StopRequest {
    StopRequest {
        intent: StopIntent::Stop,
        drain_terminals: false,
        source: "signal",
        marker: None,
    }
}

/// Each SIGTERM the fixture recorded, in order.
fn sigterms(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("sigterm.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Spawn `spawn`'s first SIGTERM record.
fn sigterm_of(home: &Path, spawn: u64) -> Option<Value> {
    sigterms(home)
        .into_iter()
        .find(|record| record["spawn"] == json!(spawn))
}

/// The wall-clock millisecond of spawn `spawn`'s SIGTERM.
fn sigterm_ms(home: &Path, spawn: u64) -> Option<u64> {
    sigterm_of(home, spawn).and_then(|record| record["ms"].as_u64())
}

/// Waits until generation 1 is attached and its op client is published.
async fn attached(ops: &WorkerOps, home: &Path) -> bool {
    ready_ran(home, 1).await
        && wait_until(ADMIT_WAIT, || {
            ops.current().is_some_and(|client| client.generation() == 1)
        })
        .await
}

/// Waits until spawn 2 ran its order and generation 2's op client is published, or the lifetime
/// ended without a respawn.
async fn respawned(life: &Lifetime, ops: &WorkerOps, home: &Path) -> bool {
    life.wait(SPAWN_WAIT, || op_call(home, 2, READY).is_some())
        .await
        && life
            .wait(ADMIT_WAIT, || {
                ops.current().is_some_and(|client| client.generation() == 2)
            })
            .await
}

/// Waits until the supervisor enters a crash backoff, so a stop committed at once lands in its
/// 1 s delay. A poll for the dead worker can see it only after that delay on a loaded host.
async fn backoff_entered(status: &mut watch::Receiver<BackendStatus>) -> bool {
    let backoff = status.wait_for(|status| matches!(status, BackendStatus::Backoff { .. }));
    tokio::time::timeout(SPAWN_WAIT, backoff)
        .await
        .is_ok_and(|seen| seen.is_ok())
}

/// Spawn 1 crashes 200 ms after its order.
fn crash_script() -> Value {
    json!({
        "periodic_groups": [FREE_A, FREE_B],
        "by_spawn": { "1": { "exit_after": READY, "exit_status": 1, "exit_delay_ms": 200 } },
    })
}

/// How many `op` frames reached spawn `spawn` after its readiness op. The recovery order calls
/// some of the same ops before it, and the fixture holds none of those, so they are left out.
/// A held op also writes a `reply` record, which this leaves out too.
fn frames(home: &Path, spawn: u64, op: &str) -> usize {
    spawn_ops(home, spawn)
        .iter()
        .filter(|record| record["kind"] == json!("op"))
        .skip_while(|record| record["name"] != json!(READY))
        .filter(|record| record["name"] == json!(op))
        .count()
}

/// The wall-clock millisecond of spawn 1's last `kind` record of `op`.
fn record_ms(home: &Path, kind: &str, op: &str) -> Option<u64> {
    records(home)
        .into_iter()
        .filter(|record| {
            record["spawn"] == json!(1) && record["kind"] == json!(kind) && record["name"] == op
        })
        .filter_map(|record| record["ms"].as_u64())
        .next_back()
}

/// The bytes of the active marker and of the source record, each None when absent.
fn marker_files(home: &Path) -> [Option<Vec<u8>>; 2] {
    [ACTIVE, SOURCE].map(|name| std::fs::read(home.join(name)).ok())
}

/// The staged `.tmp` siblings left in `home`.
fn temps(home: &Path) -> Vec<String> {
    std::fs::read_dir(home)
        .expect("the home lists")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect()
}

/// Python's own writer, through the synced repository venv.
const PYTHON_WRITE: &str = r#"
import json, sys
from pathlib import Path
from gobby.shutdown_intent import write_shutdown_intent
write_shutdown_intent(sys.argv[2], sys.argv[3], home=Path(sys.argv[1]), details=json.loads(sys.argv[4]))
"#;

/// Writes a marker into `home` as Python's CLI does.
fn python_write(home: &Path, source: &str, intent: &str, details: &Value) {
    let repo = repo_root();
    let output = std::process::Command::new(repo.join(".venv/bin/python"))
        .args(["-c", PYTHON_WRITE])
        .arg(home)
        .args([source, intent, &details.to_string()])
        .current_dir(&repo)
        .output()
        .expect("the repository venv's python runs");
    assert!(
        output.status.success(),
        "Python's writer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The pids spawn `spawn` started at boot: its same-group child and its own-session child.
fn descendants(home: &Path, spawn: u64) -> Option<(u32, u32)> {
    let pid =
        |record: &Value, key: &str| record[key].as_u64().and_then(|pid| u32::try_from(pid).ok());
    std::fs::read_to_string(home.join("descendants.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|record| record["spawn"] == json!(spawn))
        .and_then(|record| Some((pid(&record, "own_group")?, pid(&record, "own_session")?)))
}

/// Ends a descendant a test left running. The fixture's descendants ignore SIGTERM, so this is
/// SIGKILL.
fn end_process(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: SIGKILL to a pid this test's fixture started; a pid already gone is ignored.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

/// How a test's marker binding writes.
enum Write {
    /// The real `publish_intent`.
    Real,
    /// Sleeps, then the real write.
    Delay(Duration),
    /// Both files written unsynced with the record Python's reader takes, then a sleep, so the
    /// publication returns this long after it began. The real write's full syncs can pass
    /// 0.4 s on a loaded host, so a test that needs the files on disk at a set instant writes
    /// them this way.
    Takes(Duration),
    /// Sleeps, then reports a rename without touching the files: for a test that times the
    /// write and reads no marker, so the real write's syncs cannot move its timing.
    Sleep(Duration),
    /// An injected I/O error.
    Fail,
    /// The first call blocks before staging until released, then writes; later calls write.
    GateFirst,
    /// Holds the slot's publish lock, as a writer inside its renames does, until released, and
    /// publishes nothing.
    HoldLock,
    /// The real write, then these bytes replace both files, as a CLI writing during the stop.
    Replace(Vec<u8>),
}

/// A test's `MarkerPublish` binding: it counts its calls and keeps each outcome.
struct TestPublish {
    write: Write,
    calls: AtomicUsize,
    entered: AtomicBool,
    open: Mutex<bool>,
    opened: Condvar,
    outcomes: Mutex<Vec<Result<Published, String>>>,
}

impl TestPublish {
    fn new(write: Write) -> Arc<Self> {
        Arc::new(Self {
            write,
            calls: AtomicUsize::new(0),
            entered: AtomicBool::new(false),
            open: Mutex::new(false),
            opened: Condvar::new(),
            outcomes: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Whether a gated call has entered the binding.
    fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }

    /// Releases a gated call. A binding never entered is left open for any later call.
    fn release(&self) {
        *lock(&self.open) = true;
        self.opened.notify_all();
    }

    fn outcomes(&self) -> Vec<Result<Published, String>> {
        lock(&self.outcomes).clone()
    }

    fn hold_until_released(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let mut open = lock(&self.open);
        while !*open {
            open = self
                .opened
                .wait(open)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// Writes `bytes` over both marker files, each through a renamed sibling.
fn replace_markers(home: &Path, bytes: &[u8]) -> std::io::Result<()> {
    for name in [SOURCE, ACTIVE] {
        let staged = home.join(format!(".{name}.replacement"));
        std::fs::write(&staged, bytes)?;
        std::fs::rename(&staged, home.join(name))?;
    }
    Ok(())
}

impl MarkerPublish for TestPublish {
    fn publish(
        &self,
        home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        source: &str,
        intent: MarkerIntent,
        details: Option<Map<String, Value>>,
    ) -> std::io::Result<Published> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let real = |details| publish_intent(home, slot, stop_id, source, intent, details);
        let outcome = match &self.write {
            Write::Real => real(details),
            Write::Delay(delay) => {
                std::thread::sleep(*delay);
                real(details)
            }
            Write::Takes(length) => {
                let began = std::time::Instant::now();
                let record = json!({
                    "source": source,
                    "intent": match intent {
                        MarkerIntent::Stop => "stop",
                        MarkerIntent::Restart => "restart",
                    },
                    "sender_pid": std::process::id(),
                    "timestamp": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("the clock is after the epoch")
                        .as_secs_f64(),
                    "details": details.unwrap_or_default(),
                });
                let outcome = serde_json::to_vec(&record)
                    .map_err(std::io::Error::other)
                    .and_then(|bytes| replace_markers(home, &bytes))
                    .map(|()| Published::Renamed);
                std::thread::sleep(length.saturating_sub(began.elapsed()));
                outcome
            }
            Write::Sleep(length) => {
                std::thread::sleep(*length);
                Ok(Published::Renamed)
            }
            Write::Fail => Err(std::io::Error::other("injected marker write failure")),
            Write::GateFirst => {
                if call == 0 {
                    self.hold_until_released();
                }
                real(details)
            }
            Write::HoldLock => {
                // Inside its renames: past the revocation check, with the lock held.
                let _held = slot.hold_publishing(stop_id);
                self.hold_until_released();
                Ok(Published::SlotClosed)
            }
            Write::Replace(bytes) => real(details).and_then(|published| {
                replace_markers(home, bytes)?;
                Ok(published)
            }),
        };
        lock(&self.outcomes).push(
            outcome
                .as_ref()
                .map(|published| *published)
                .map_err(ToString::to_string),
        );
        outcome
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_phases_run_w0_through_w5_in_order() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, termed) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_stop());
            life.wait(SPAWN_WAIT, || sigterm_of(&home, 1).is_some())
                .await
        })
        .await;
    assert!(termed, "the stop's SIGTERM reached the worker");
    assert_eq!(
        exit.expect("the lifetime ends cleanly"),
        SupervisorExit::Stopped,
        "a committed plain stop stops the supervisor"
    );
    assert_eq!(
        lines.phases(),
        STOPPED_PHASES,
        "each worker phase is logged once, in order, then the supervisor's teardown phases"
    );
}
