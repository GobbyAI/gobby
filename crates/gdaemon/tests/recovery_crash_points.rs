//! The recovery crash-point corpus (`tests/contracts/recovery_crash_points.json`):
//! each case seeds a temporary home and run database, starts the full daemon with the park
//! bootstrap, parks, raises or kills at one recovery slot, relaunches after a kill, waits for the
//! end of the order, and snapshots the seeded tables, the inbox and the startup-progress row. A
//! stop-kill case lets the order end first, then kills before a stop or where the stop parked in
//! Python's shutdown sequence, and relaunches.
//!
//! The Rust leg serves the `rust_runner_serve_fixture` example, whose worker runs the recovery
//! order and replays the recorded Python end state. A Rust-only case asserts its authored `expect`.
//! The retained Python leg metadata describes the recording rather than a live replay. The
//! corpus checks need no database. Daemon tests fail when `DATABASE_URL` is unset.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::{
    FullDaemon, SeedContext, checkout_python, required_test_hub_url,
};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::common::barrier_fault::{
    FenceLatch, backend_ended, break_lookup, classification_failures, fenced, restore_lookup,
    spoil_fence, spoiled_fence_failures,
};
use super::common::rust_serve;
use super::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const CORPUS: &str = "tests/contracts/recovery_crash_points.json";
const ORDER: &str = "tests/contracts/recovery_order.json";
const BOOTSTRAP: &str = "tests/e2e/recovery_park_bootstrap.py";
const SEED_SCRIPT: &str = "tests/e2e/recovery_seed.py";
/// The files the park bootstrap writes in the daemon's home.
const BOOTED: &str = "recovery-booted";
const BOOTS: &str = "recovery-boots.jsonl";
const PARK: &str = "recovery-park.json";
const PARKED: &str = "recovery-parked";
const RAISED: &str = "recovery-raised";
const LOOKUP_FAILED: &str = "recovery-lookup-failed";
const READY: &str = "recovery-ready.json";
/// Under `transport: record`: the readiness op's per-pid record of the sessions holding a
/// live-wake variable, the recorded transport sends and the acknowledgements.
const READY_LOG: &str = "recovery-ready.jsonl";
const TRANSPORT: &str = "recovery-transport.jsonl";
const ACKS: &str = "recovery-acks.jsonl";
const CASE_FILE: &str = "recovery-case.json";
/// Why the native classification failed when it could not read an unresolved run.
const LOOKUP_INCOMPLETE: &str =
    "the hook replay barrier is incomplete: an unresolved lookup failed";
/// The harness's readiness ceiling. The park bootstrap marks readiness at process entry, so this
/// covers the whole boot; a red case whose order never runs waits all of it.
const RECOVERY_WAIT: Duration = Duration::from_secs(300);
/// The gap between the two snapshots of the stability check.
const STABILITY_GAP: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);
/// The slots whose outcome the later slots consume.
const BARRIER_SLOTS: [&str; 2] = ["hook_inbox_drain", "hook_barrier_classification"];
const DRAIN_SLOT: &str = BARRIER_SLOTS[0];
const READY_SLOT: &str = "recovery_ready";
/// A case killed around a stop once the order has ended: before any SIGTERM, or after gdaemon's
/// SIGTERM where the worker parked in Python's shutdown sequence.
const STOP_KILL: &str = "stop_kill";
const BEFORE_SIGTERM: &str = "before_sigterm";
/// Each need and the later port chunk that owns it.
const NEED_OWNERS: [(&str, &str); 4] = [
    ("hook_route", "R5"),
    ("hook_manager", "R5"),
    ("terminal_host", "R5"),
    ("periodic", "R4"),
];
/// A crash-point case the corpus does not record because a later chunk owns it: its
/// checkpoint, the slot it is killed before, and the chunk that authors it.
struct OwnedLater {
    case: &'static str,
    checkpoint: u64,
    slot: &'static str,
    owner: &'static str,
}
/// The cases a later chunk owns. None remain: the terminal-backed cases run against a real pane
/// that the bootstrap opens on the started terminal host, so the corpus records them.
const OWNED_LATER: [OwnedLater; 0] = [];
/// The checkpoint-3 cases, including the no-live-transport and pipeline delivery cases.
const CHECKPOINT_3_CASES: usize = 30;
/// The stale pending run every barrier raise case seeds for the sweep: the monitor's 60-minute
/// pending timeout has passed for a run created two hours before seeding.
const SWEEPABLE_AGE_MINUTES: u64 = 120;
const SYNTHETIC_AGENT: &str = "r3-probe-agent";
/// The two-leg case whose recorded Python end state shows the monitor sweeping that stale run.
const MONITOR_CONTROL: &str = "monitor-stale-pending-kill-before-startup";
const RESUME_KEYS: [&str; 2] = ["reconciliation_pending", "daemon_stop_resume_phase"];
/// The path a case names in `characterizes` when it pins a completion whose recipient has no live
/// transport: the notification is persisted without a wake request and nothing is sent. The
/// worker keeps the subscriber row for a later startup pass; the full runner removes it.
const NO_LIVE_TRANSPORT: &str = "no_live_transport";
/// A residue envelope lies at least an hour before seeding, a live one a day after it.
const RESIDUE_BEFORE_MS: i64 = 3_600_000;
const LIVE_AFTER_MS: i64 = 86_400_000;
const CAPABILITY: &str = "hook-response.v1";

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

/// Always `Some`: a missing hub panics.
fn test_hub() -> Option<String> {
    Some(required_test_hub_url())
}

fn read_json(relative: &str) -> Value {
    let path = Path::new(REPO_ROOT).join(relative);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn cases() -> Vec<Value> {
    read_json(CORPUS)["cases"]
        .as_array()
        .expect("the corpus lists its cases")
        .clone()
}

/// The environment variable that narrows a run to named cases.
const CASE_FILTER: &str = "RECOVERY_CRASH_POINT_CASES";

/// The cases a run covers. `RECOVERY_CRASH_POINT_CASES` holds a comma-separated list of case
/// names; whitespace around each name is trimmed and empty entries are ignored. When the variable
/// is unset, or names no case, every case is selected. When it names a case the corpus does not
/// hold, the helper panics with the unknown names and every valid name. The test of a case that is
/// not selected passes without starting a daemon. A run of one case on every leg it has:
///
/// ```text
/// RECOVERY_CRASH_POINT_CASES=session-step-raises-later-slots-run \
///   cargo nextest run --profile ci -p gobby-daemon --test suite \
///   -E 'test(/^recovery_crash_points::(python|rust)_leg_/)'
/// ```
///
/// A full run leaves the variable unset. `every_filled_slot_has_empty_needs_kill_cases` reads the
/// whole corpus through `cases` and ignores the selection.
fn selected_cases() -> Vec<Value> {
    let all = cases();
    let Ok(filter) = std::env::var(CASE_FILTER) else {
        return all;
    };
    let wanted: Vec<&str> = filter
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if wanted.is_empty() {
        return all;
    }
    let valid: Vec<&str> = all.iter().map(name).collect();
    let unknown: Vec<&str> = wanted
        .iter()
        .copied()
        .filter(|entry| !valid.contains(entry))
        .collect();
    if !unknown.is_empty() {
        let unknown = unknown.join(", ");
        let valid = valid.join(", ");
        panic!("{CASE_FILTER} names no case in the corpus: {unknown}. Valid names: {valid}");
    }
    let selected: Vec<Value> = all
        .into_iter()
        .filter(|case| wanted.contains(&name(case)))
        .collect();
    let names: Vec<&str> = selected.iter().map(name).collect();
    let names = names.join(", ");
    eprintln!("{CASE_FILTER} selects {} case(s): {names}", selected.len());
    selected
}

fn name(case: &Value) -> &str {
    case["name"].as_str().unwrap_or("<unnamed>")
}

fn legs(case: &Value) -> Vec<&str> {
    case["legs"]
        .as_array()
        .map(|legs| legs.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn has_leg(case: &Value, leg: Leg) -> bool {
    legs(case).contains(&leg.name())
}

fn rust_only(case: &Value) -> bool {
    legs(case) == [Leg::Rust.name()]
}

fn needs_nothing(case: &Value) -> bool {
    case["needs"].as_array().is_some_and(Vec::is_empty)
}

/// The needs the Rust leg provides. Its worker is the real Python worker, whose runner starts the
/// terminal host and the hook manager. gdaemon itself serves the hook route and runs the periodic
/// inbox drain.
const RUST_LEG_PROVIDES: [&str; 4] = ["terminal_host", "hook_manager", "hook_route", "periodic"];

/// Whether the Rust leg can replay the case: every need it names is one the Rust leg provides.
fn rust_leg_serves(case: &Value) -> bool {
    case["needs"].as_array().is_some_and(|needs| {
        needs.iter().all(|need| {
            need.as_str()
                .is_some_and(|need| RUST_LEG_PROVIDES.contains(&need))
        })
    })
}
fn point_kind(case: &Value) -> &str {
    case["point"]["kind"].as_str().unwrap_or("none")
}

fn point_step(case: &Value) -> &str {
    case["point"]["step"].as_str().unwrap_or("")
}

fn is_once(case: &Value) -> bool {
    case["point"]["once"] == json!(true)
}

fn kills_before(case: &Value, slot: &str) -> bool {
    point_kind(case) == "kill" && point_step(case) == slot
}

fn raises_in_barrier(case: &Value) -> bool {
    point_kind(case) == "raise" && BARRIER_SLOTS.contains(&point_step(case))
}

fn fails_run_lookup(case: &Value) -> bool {
    point_kind(case) == "fail_run_lookup"
}

fn characterizes_no_live_transport(case: &Value) -> bool {
    case["characterizes"]["path"] == json!(NO_LIVE_TRANSPORT)
}

/// The end state a recorded case expects on the Rust leg: its Python recording with each table
/// its `rust_leg` names replaced, and its pane log when `rust_leg` names one, where the worker's
/// result differs from the full runner's.
fn rust_leg_expected(case: &Value) -> Value {
    let mut expected = case["expected"].clone();
    for (table, rows) in case["rust_leg"]["tables"].as_object().into_iter().flatten() {
        expected["tables"][table] = rows.clone();
    }
    if let Some(panes) = case["rust_leg"].get("panes") {
        expected["panes"] = panes.clone();
    }
    expected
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

/// Runs the seed script's `command` for the case written in `home` and parses its last line.
fn run_seed_script(
    command: &str,
    database_url: &str,
    home: &Path,
    leg: Leg,
) -> Result<Value, String> {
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
        .map_err(|error| format!("run the recovery seed: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "the recovery seed {command} exited with {}:\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let last = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| format!("the recovery seed {command} printed nothing"))?;
    serde_json::from_str(last).map_err(|error| format!("the recovery seed's output: {error}"))
}

/// What the seed step leaves for the case flow: the run database's URL and the post-seed
/// snapshot.
#[derive(Default)]
struct Seeded {
    database_url: String,
    snapshot: Value,
    /// Each seeded session's id by its label.
    session_ids: Value,
    /// Each seeded agent run's id by its label.
    run_ids: Value,
    /// The run whose row carries the native classification's fault.
    fault_run: String,
    /// Holds that run's row until the kill of a kill-before-classification case.
    latch: Option<FenceLatch>,
}

/// Whether the case's point sits in gdaemon's own barrier classification, which no worker
/// bootstrap can park or raise. Its faults are in the run database instead.
fn native_classification(case: &Value, leg: Leg) -> bool {
    leg == Leg::Rust && point_step(case) == BARRIER_SLOTS[1]
}

/// Arms the case's fault for the native classification, before the daemon starts.
fn seed_native_fault(case: &Value, slot: &mut Seeded) -> Result<(), String> {
    let label = case["point"]["run"]
        .as_str()
        .or_else(|| case["seed"]["envelopes"][0]["run"].as_str())
        .ok_or("the classification case names no run")?;
    let run = slot.run_ids[label]
        .as_str()
        .ok_or_else(|| format!("the seed returned no id for run {label}"))?
        .to_owned();
    match point_kind(case) {
        "kill" => slot.latch = Some(FenceLatch::hold(&slot.database_url, &run)?),
        "raise" => spoil_fence(&slot.database_url, &run)?,
        "fail_run_lookup" => break_lookup(&slot.database_url, &run)?,
        kind => return Err(format!("no native classification fault for {kind}")),
    }
    slot.fault_run = run;
    Ok(())
}

/// Checks that the case's own fault failed the native classification, after an order ended.
fn native_fault_failures(case: &Value, home: &Path, database_url: &str, run: &str) -> Vec<String> {
    match point_kind(case) {
        "raise" => {
            let ended = json_lines(home, READY_LOG).len();
            spoiled_fence_failures(home, database_url, run, ended, || boots(home))
        }
        "fail_run_lookup" if classification_failures(home, LOOKUP_INCOMPLETE) == 0 => {
            vec![format!(
                "the daemon log names no classification failure with {LOOKUP_INCOMPLETE:?}"
            )]
        }
        _ => Vec::new(),
    }
}

fn needs_hook_route(case: &Value) -> bool {
    case["needs"]
        .as_array()
        .is_some_and(|needs| needs.contains(&json!("hook_route")))
}

/// Whether the case's kill lands on gdaemon's own inbox drain. The worker bootstrap parks only
/// Python's drain, so an obstructed ledger holds the native one before its first dispatch.
fn native_drain_kill(case: &Value, leg: Leg) -> bool {
    leg == Leg::Rust && needs_hook_route(case) && kills_before(case, DRAIN_SLOT)
}

fn ledger(home: &Path) -> PathBuf {
    home.join("hooks/inbox/processed")
}

/// Makes the native marker lookup fail: a plain file takes the place of the ledger's directory.
fn obstruct_ledger(home: &Path) -> Result<(), String> {
    let ledger = ledger(home);
    std::fs::remove_dir(&ledger)
        .and_then(|()| std::fs::write(&ledger, []))
        .map_err(|error| format!("obstruct the fixture ledger: {error}"))
}

/// The phase of each dispatch the native drain settled for the envelope, from its own log event.
/// Python's drain writes no such event.
fn native_settlements(home: &Path, envelope: &str) -> Vec<&'static str> {
    std::fs::read_to_string(home.join("logs/hooks.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("hook_inbox_dispatch_settled") && line.contains(envelope))
        .map(|line| {
            ["recovery", "periodic"]
                .into_iter()
                .find(|phase| line.contains(&format!("phase={phase}")))
                .unwrap_or("unknown")
        })
        .collect()
}

/// Checks that the native drain settled each seeded envelope once: a residue envelope in the
/// recovery pass, a live one in a periodic pass. `settled` is false before the relaunch.
fn native_drain_failures(case: &Value, home: &Path, settled: bool) -> Vec<String> {
    let ids: Value = std::fs::read_to_string(home.join("recovery-envelopes.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let mut failures = Vec::new();
    for envelope in case["seed"]["envelopes"].as_array().into_iter().flatten() {
        let label = envelope["label"].as_str().unwrap_or("");
        let Some(id) = ids[label].as_str() else {
            failures.push(format!("fixture: the seed names no envelope {label}"));
            continue;
        };
        let expected = match envelope["kind"].as_str() {
            _ if !settled => vec![],
            Some("residue") => vec!["recovery"],
            _ => vec!["periodic"],
        };
        let phases = native_settlements(home, id);
        if phases != expected {
            failures.push(format!(
                "the native drain settled {label} in {expected:?}: {phases:?}"
            ));
        }
    }
    failures
}

fn seed_step(
    mut case: Value,
    leg: Leg,
    seeded: Arc<Mutex<Seeded>>,
) -> impl FnOnce(&SeedContext<'_>) -> Result<String, String> {
    move |context| {
        let key = python_seed(context)?;
        let native_drain = native_drain_kill(&case, leg);
        if native_drain {
            case["point"] = json!({"kind": "none", "step": null});
        }
        // These crash points wrap Python's drain. Keep the original fault matrix on that owner.
        if leg == Leg::Rust
            && point_step(&case) == DRAIN_SLOT
            && matches!(point_kind(&case), "kill" | "raise")
        {
            let path = context.home.join("bootstrap.yaml");
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("read fixture bootstrap: {error}"))?;
            let yaml = gobby_runtime::yaml::load(&text)
                .map_err(|_| "parse fixture bootstrap".to_owned())?;
            let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
                .map_err(|_| "convert fixture bootstrap to JSON".to_owned())?;
            bootstrap["front_door"]["routes"]["hooks"] = json!("proxy");
            bootstrap["front_door"]["routes"]["memory"] = json!("proxy");
            std::fs::write(path, bootstrap.to_string())
                .map_err(|error| format!("pin the Python hook drain: {error}"))?;
        }
        std::fs::write(context.home.join(CASE_FILE), case.to_string())
            .map_err(|error| format!("write the case: {error}"))?;
        let output = run_seed_script("seed", context.database_url, context.home, leg)?;
        let mut slot = seeded.lock().map_err(|_| "the seed slot is poisoned")?;
        slot.database_url = context.database_url.to_owned();
        slot.snapshot = output["seeded"].clone();
        slot.session_ids = output["session_ids"].clone();
        slot.run_ids = output["run_ids"].clone();
        if native_classification(&case, leg) {
            seed_native_fault(&case, &mut slot)?;
        }
        if native_drain {
            obstruct_ledger(context.home)?;
        }
        Ok(key)
    }
}

/// The daemon's home: the harness root's `home` subdirectory.
fn home_of(daemon: &FullDaemon) -> PathBuf {
    daemon.home().join("home")
}

/// The startup-progress row's `restart_recovery_pending`, or `None` while the row does not
/// answer it (the proxied Python route omits the key before the tracker exists).
fn row_pending(daemon: &FullDaemon) -> Option<bool> {
    let url = format!("{}/api/admin/startup-progress", daemon.front_door());
    let response = agent()
        .get(&url)
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .call()
        .ok()?;
    let body: Value = serde_json::from_str(&response.into_string().ok()?).ok()?;
    body["restart_recovery_pending"].as_bool()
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

/// The JSON lines the park bootstrap appended to `name` in `home`.
fn json_lines(home: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join(name))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or(Value::Null))
        .collect()
}

fn boots(home: &Path) -> usize {
    json_lines(home, BOOTS).len()
}

/// How many workers booted for how many launches, for a failure that waited in vain: a count
/// above the launches means gdaemon replaced a worker during the wait.
fn boots_note(home: &Path, launches: usize) -> String {
    format!(
        "; {BOOTS} holds {} worker boot(s) for {launches} launch(es)",
        boots(home)
    )
}

/// A list in a fixed order, so lists compare as multisets.
fn sorted(mut values: Vec<Value>) -> Value {
    values.sort_by_key(Value::to_string);
    Value::Array(values)
}

/// The wake seams a `transport: record` case observed, with each session and run id read back as
/// its seeded label: the transport sends and the acknowledgements, split between the first worker
/// (the first line of the boot log) and every later one, and the sessions holding a live-wake
/// variable and the completion subscriber rows when the first worker's readiness op ran (`null`
/// when it never ran).
fn wake_seams(home: &Path, session_ids: &Value, run_ids: &Value) -> Value {
    let first_pid = json_lines(home, BOOTS)
        .first()
        .map(|boot| boot["pid"].clone());
    let label = |id: &Value| -> Value {
        [session_ids, run_ids]
            .iter()
            .filter_map(|ids| ids.as_object())
            .flat_map(|ids| ids.iter())
            .find(|(_, seeded)| *seeded == id)
            .map_or_else(|| id.clone(), |(label, _)| json!(label))
    };
    let split = |lines: Vec<Value>, entry: &dyn Fn(&Value) -> Value| -> Value {
        let (first, later): (Vec<Value>, Vec<Value>) = lines
            .into_iter()
            .partition(|line| Some(&line["pid"]) == first_pid.as_ref());
        json!({
            "first_boot": sorted(first.iter().map(entry).collect()),
            "later_boots": sorted(later.iter().map(entry).collect()),
        })
    };
    let ack = |line: &Value| -> Value {
        match line["ack"].as_str() {
            Some("live_wake") => {
                json!({"ack": "live_wake", "session": label(&line["session_id"])})
            }
            Some("subscriber_removed") => {
                let sessions = line["session_ids"]
                    .as_array()
                    .map(|ids| sorted(ids.iter().map(label).collect()))
                    .unwrap_or(Value::Null);
                json!({
                    "ack": "subscriber_removed",
                    "completion": label(&line["completion_id"]),
                    "sessions": sessions,
                })
            }
            _ => {
                let mut entry = line.clone();
                if let Some(fields) = entry.as_object_mut() {
                    fields.remove("pid");
                }
                entry
            }
        }
    };
    let first_ready = json_lines(home, READY_LOG)
        .into_iter()
        .find(|line| Some(&line["pid"]) == first_pid.as_ref());
    let first_live_wake = first_ready.as_ref().map_or(Value::Null, |line| {
        let holders = line["live_wake"].as_array().cloned().unwrap_or_default();
        sorted(holders.iter().map(label).collect())
    });
    let first_subscribers = first_ready.as_ref().map_or(Value::Null, |line| {
        let rows = line["subscribers"].as_array().cloned().unwrap_or_default();
        sorted(
            rows.iter()
                .map(|row| {
                    json!({
                        "completion": label(&row["completion_id"]),
                        "session": label(&row["session_id"]),
                    })
                })
                .collect(),
        )
    });
    json!({
        "transport": split(json_lines(home, TRANSPORT), &|line| label(&line["session_id"])),
        "acks": split(json_lines(home, ACKS), &ack),
        "live_wake_first_boot": first_live_wake,
        "subscribers_first_boot": first_subscribers,
    })
}

/// One leg's run of a case. `failures` holds the flow's own failed assertions; the snapshot is
/// compared by the caller.
struct Run {
    snapshot: Value,
    seeded: Value,
    seams: Value,
    stable: bool,
    failures: Vec<String>,
}

/// One case end to end: seed, start, park, raise or kill, relaunch after a kill, wait for the
/// order, snapshot. An `Err` is a failure that ends the case before its snapshot. `replaced` is
/// the Rust-only `expect.replaced`.
fn run_case(case: &Value, leg: Leg, replaced: Option<bool>) -> Result<Run, String> {
    let seeded = Arc::new(Mutex::new(Seeded::default()));
    let serve = rust_serve();
    let mut daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&serve)
        .seed(seed_step(case.clone(), leg, Arc::clone(&seeded)))
        .start()
        .map_err(|error| format!("the daemon starts: {error}"))?;
    let home = home_of(&daemon);
    let (kind, step) = (point_kind(case), point_step(case));
    let mut failures = Vec::new();
    let mut launches = 1;

    // A stop kill: the order ends, then the worker is killed before a stop, or gdaemon is asked
    // to stop and the worker is killed where it parked in Python's shutdown sequence.
    if kind == STOP_KILL {
        if !wait_until(RECOVERY_WAIT, || row_pending(&daemon) == Some(false)) {
            return Err(format!(
                "the order ended before the stop: the row did not report \
                 restart_recovery_pending false within {RECOVERY_WAIT:?}{}",
                boots_note(&home, launches)
            ));
        }
        if step != BEFORE_SIGTERM {
            daemon
                .request_stop()
                .map_err(|error| format!("request_stop: {error}"))?;
            if !wait_until(RECOVERY_WAIT, || home.join(PARKED).exists()) {
                return Err(format!(
                    "the stop parked at {step}: no {PARKED} within {RECOVERY_WAIT:?}{}",
                    boots_note(&home, launches)
                ));
            }
        }
    }

    // Step 2: the park, the raise or the lookup failure happened, unless the order ran past it.
    // The worker signals none of them for the native classification: a kill waits for the held
    // fence update, and a failure is read from the daemon log once the order ended.
    let native = native_classification(case, leg);
    let (fault_url, fault_run, mut latch) = {
        let mut slot = seeded.lock().map_err(|_| "the seed slot is poisoned")?;
        (
            slot.database_url.clone(),
            slot.fault_run.clone(),
            slot.latch.take(),
        )
    };
    let mut held_backend = None;
    if let Some(latch) = latch.as_mut() {
        let waited = wait_until(RECOVERY_WAIT, || {
            held_backend = latch.waiting();
            held_backend.is_some()
        });
        if !waited {
            return Err(format!(
                "the {kind} at {step} happened: no fence update waited on the held run within \
                 {RECOVERY_WAIT:?}{}",
                boots_note(&home, launches)
            ));
        }
    }
    let native_drain = native_drain_kill(case, leg);
    if native_drain {
        let mut first = Value::Null;
        let ended = wait_until(RECOVERY_WAIT, || {
            first = std::fs::read(home.join(READY))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or(Value::Null);
            !first.is_null()
        });
        if !ended {
            return Err(format!(
                "the native drain failed before the kill: no {READY} within {RECOVERY_WAIT:?}{}",
                boots_note(&home, launches)
            ));
        }
        if first["failed_steps"] != json!([DRAIN_SLOT, "periodic_monitor_not_admittable"]) {
            failures.push(format!(
                "the native drain is the one failed slot before the kill: {}",
                first["failed_steps"]
            ));
        }
        failures.extend(native_drain_failures(case, &home, false));
    }
    let signal = match kind {
        _ if native || native_drain => None,
        "kill" | "park" => Some(PARKED),
        "raise" => Some(RAISED),
        "fail_run_lookup" => Some(LOOKUP_FAILED),
        _ => None,
    };
    if let Some(signal) = signal {
        let mut ran_past = false;
        let seen = wait_until(RECOVERY_WAIT, || {
            if home.join(signal).exists() {
                return true;
            }
            ran_past = row_pending(&daemon) == Some(false);
            ran_past
        });
        if !seen || ran_past {
            return Err(format!(
                "the {kind} at {step} happened: no {signal} within {RECOVERY_WAIT:?}{}{}",
                if ran_past {
                    " (the order reached readiness without it)"
                } else {
                    ""
                },
                boots_note(&home, launches)
            ));
        }
    }
    // Step 3: kill, clear the directive and the signals, relaunch.
    if kind == "kill" || kind == STOP_KILL {
        daemon
            .kill_hard()
            .map_err(|error| format!("kill_hard: {error}"))?;
        // The killed daemon's backend may only notice once the row is free. Had it committed its
        // fence, the kill would have come after the classification's effect.
        if let (Some(latch), Some(backend)) = (latch.take(), held_backend) {
            latch.release();
            if !wait_until(RECOVERY_WAIT, || {
                backend_ended(&fault_url, backend) == Ok(true)
            }) {
                return Err(format!(
                    "the killed daemon's backend outlived the released row by {RECOVERY_WAIT:?}"
                ));
            }
            if fenced(&fault_url, &fault_run)? {
                return Err("the kill came before the run was fenced: it is fenced".to_owned());
            }
        }
        for file in [PARK, PARKED, RAISED, LOOKUP_FAILED, READY] {
            let _ = std::fs::remove_file(home.join(file));
        }
        if native_drain {
            std::fs::remove_file(ledger(&home))
                .map_err(|error| format!("clear the fixture ledger: {error}"))?;
        }
        daemon
            .relaunch()
            .map_err(|error| format!("relaunch: {error}"))?;
        launches += 1;
    }
    // Step 4: the end of the order. A raise or a lookup failure that repeats in every attempt
    // ends at the readiness op; a `once` failure ends when the replacement reaches readiness. A
    // raise in a two-leg case is one a step's own guard catches, so no slot fails and its order
    // reaches readiness. Only the Rust leg's worker calls the wrapped readiness op; the full
    // runner sets its flag inline, so the Python leg writes no readiness file.
    let repeats = matches!(kind, "raise" | "fail_run_lookup") && !is_once(case);
    let repaired = native && kind == "fail_run_lookup" && is_once(case);
    if repaired {
        // The fault stays in the row until it is taken out, after the first worker reported it.
        if !wait_until(RECOVERY_WAIT, || !json_lines(&home, READY_LOG).is_empty()) {
            return Err(format!(
                "the first order ended after the {kind} at {step}: no {READY_LOG} within \
                 {RECOVERY_WAIT:?}{}",
                boots_note(&home, launches)
            ));
        }
        restore_lookup(&fault_url, &fault_run)?;
        // With no second worker yet, no second classification can have begun.
        let booted = boots(&home);
        if booted != launches {
            return Err(format!(
                "fixture: the run was restored before the replacement's classification began: \
                 {BOOTS} already holds {booted} worker boot(s)"
            ));
        }
        let first = &json_lines(&home, READY_LOG)[0]["failed_steps"];
        if !first
            .as_array()
            .is_some_and(|failed| failed.contains(&json!(step)))
        {
            failures.push(format!("the first order names the failed {step}: {first}"));
        }
    }
    if repeats && (rust_only(case) || leg == Leg::Rust) {
        if !wait_until(RECOVERY_WAIT, || home.join(READY).exists()) {
            return Err(format!(
                "the order ended after the {kind} at {step}: no {READY} within \
                 {RECOVERY_WAIT:?}{}",
                boots_note(&home, launches)
            ));
        }
        let ready: Value = std::fs::read_to_string(home.join(READY))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        // A raising slot that withholds a slot the periodic monitor's admission needs also
        // reports the monitor as not admittable; such a case lists both in `failed_steps`.
        let failed = if rust_only(case) {
            case["expect"]
                .get("failed_steps")
                .cloned()
                .unwrap_or_else(|| json!([step]))
        } else {
            json!([])
        };
        if ready["failed_steps"] != failed {
            failures.push(format!(
                "the readiness op names exactly the failed slots {failed}: {}",
                ready["failed_steps"]
            ));
        }
    }
    let row_stays_pending = repeats && rust_only(case);
    if !row_stays_pending && !wait_until(RECOVERY_WAIT, || row_pending(&daemon) == Some(false)) {
        failures.push(format!(
            "the order ended: the row did not report restart_recovery_pending false within \
             {RECOVERY_WAIT:?}{}",
            boots_note(&home, launches)
        ));
    }
    if native {
        failures.extend(native_fault_failures(case, &home, &fault_url, &fault_run));
    }
    if repaired {
        let second = json_lines(&home, READY_LOG)
            .get(1)
            .map_or(Value::Null, |line| line["failed_steps"].clone());
        if second != json!([]) {
            failures.push(format!(
                "fixture: the replacement's order ran on the restored run and failed no slot: \
                 {second}"
            ));
        }
    }
    // Step 5: settle.
    let settle = case["settle_seconds"].as_u64().unwrap_or(1);
    std::thread::sleep(Duration::from_secs(settle));
    match replaced {
        Some(true) => {
            if !wait_until(RECOVERY_WAIT, || boots(&home) > launches) {
                failures.push(format!(
                    "the worker was replaced: {BOOTS} gained no line beyond the {launches} \
                     launch(es) within {RECOVERY_WAIT:?}"
                ));
            }
        }
        Some(false) if boots(&home) != launches => failures.push(format!(
            "the worker was not replaced: {BOOTS} holds {} lines for {launches} launch(es)",
            boots(&home)
        )),
        _ => {}
    }
    // Step 6: two snapshots, the stability check's gap apart.
    let (database_url, seed_snapshot, session_ids, run_ids) = {
        let slot = seeded.lock().map_err(|_| "the seed slot is poisoned")?;
        (
            slot.database_url.clone(),
            slot.snapshot.clone(),
            slot.session_ids.clone(),
            slot.run_ids.clone(),
        )
    };
    let take = |daemon: &FullDaemon| -> Result<Value, String> {
        let mut snapshot = run_seed_script("snapshot", &database_url, &home, leg)?;
        snapshot["restart_recovery_pending"] = json!(row_pending(daemon));
        Ok(snapshot)
    };
    let first = take(&daemon)?;
    std::thread::sleep(STABILITY_GAP);
    let second = take(&daemon)?;
    let seams = wake_seams(&home, &session_ids, &run_ids);
    if leg == Leg::Rust && needs_hook_route(case) {
        failures.extend(native_drain_failures(case, &home, true));
    }
    match daemon.teardown() {
        Ok(report) if report.processes_alive_at_drop => {
            failures.push("teardown left processes alive".to_owned());
        }
        Ok(_) => {}
        Err(error) => failures.push(format!("teardown: {error}")),
    }
    Ok(Run {
        stable: first == second,
        snapshot: first,
        seeded: seed_snapshot,
        seams,
        failures,
    })
}

#[test]
fn native_hook_drain_failure_keeps_residue_for_the_replacement() -> anyhow::Result<()> {
    if test_hub().is_none() {
        return Ok(());
    }
    let mut case = cases()
        .into_iter()
        .find(|case| name(case) == "barrier-residue-replayed")
        .expect("the recorded pre-bind residue fixture exists");
    case["point"] = json!({"kind": "none", "step": null});
    let envelopes = case["seed"]["envelopes"]
        .as_array_mut()
        .expect("the recorded fixture has inbox envelopes");
    let residue = envelopes[0].clone();
    for (label, hook_type) in [
        ("stale-tool", "PreToolUse"),
        ("stale-permission", "PermissionRequest"),
    ] {
        let mut decision = residue.clone();
        decision["label"] = json!(label);
        decision["hook_type"] = json!(hook_type);
        envelopes.push(decision);
    }
    let seeded = Arc::new(Mutex::new(Seeded::default()));
    let seed = seed_step(case, Leg::Rust, Arc::clone(&seeded));
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(move |context| {
            let key = seed(context)?;
            obstruct_ledger(context.home)?;
            Ok(key)
        })
        .start()?;
    let home = home_of(&daemon);
    let ready = home.join(READY);
    assert!(
        wait_until(RECOVERY_WAIT, || ready.is_file()),
        "the first worker reports readiness"
    );
    let first: Value = serde_json::from_slice(&std::fs::read(&ready)?)?;
    // The drain is the sole failed recovery slot. Its failure also prevents monitor admission.
    assert_eq!(
        first["failed_steps"],
        json!([DRAIN_SLOT, "periodic_monitor_not_admittable"])
    );
    assert!(first["pid"].is_u64());
    assert!(
        home.join("hooks/inbox/.drain.lock").is_file(),
        "the native drain ran"
    );
    let database_url = seeded
        .lock()
        .expect("the seed completed")
        .database_url
        .clone();
    let snapshot = || run_seed_script("snapshot", &database_url, &home, Leg::Rust);
    assert_eq!(
        snapshot().map_err(anyhow::Error::msg)?["inbox"]["pending"],
        json!(["residue", "stale-permission", "stale-tool"])
    );

    std::fs::remove_file(ledger(&home))?;
    assert!(
        wait_until(RECOVERY_WAIT, || {
            let Ok(bytes) = std::fs::read(&ready) else {
                return false;
            };
            let Ok(replacement) = serde_json::from_slice::<Value>(&bytes) else {
                return false;
            };
            if !replacement["pid"].is_u64()
                || replacement["pid"] == first["pid"]
                || replacement["failed_steps"] != json!([])
            {
                return false;
            }
            let url = format!("{}/api/health", daemon.front_door());
            agent()
                .get(&url)
                .call()
                .ok()
                .and_then(|response| response.into_string().ok())
                .and_then(|body| serde_json::from_str::<Value>(&body).ok())
                .is_some_and(|body| body["gdaemon"]["admission"]["state"] == "open")
        }),
        "the replacement worker completes recovery and opens admission"
    );
    // A successful dispatch produces a processed marker. Expired decisions disappear
    // without one, while the adjacent ordinary envelope is processed by the same drain.
    assert_eq!(
        snapshot().map_err(anyhow::Error::msg)?["inbox"],
        json!({"pending": [], "processed": {"residue": "processed"}, "quarantined": {}})
    );
    assert!(!daemon.teardown()?.processes_alive_at_drop);
    Ok(())
}

/// Replays one case's recorded end state on `leg`; returns the failures, prefixed by the case.
/// The Rust leg expects the recording with the case's `rust_leg` tables in place.
fn replay_recorded(case: &Value, leg: Leg) -> Vec<String> {
    let label = format!("{} ({} leg)", name(case), leg.name());
    if case["expected"].is_null() {
        return vec![format!("{label}: no recorded end state")];
    }
    let expected = match leg {
        Leg::Python => case["expected"].clone(),
        Leg::Rust => rust_leg_expected(case),
    };
    match run_case(case, leg, None) {
        Err(failure) => vec![format!("{label}: {failure}")],
        Ok(run) => {
            let mut failures: Vec<String> = run
                .failures
                .into_iter()
                .map(|failure| format!("{label}: {failure}"))
                .collect();
            if run.snapshot != expected {
                failures.push(format!(
                    "{label}: the end state equals the recording\n  recorded: {expected}\n  \
                     observed: {}\n  snapshots agreed across {STABILITY_GAP:?}: {}",
                    run.snapshot, run.stable
                ));
            }
            failures
        }
    }
}

/// Replays one Rust-only case against its authored `expect`.
fn replay_expect(case: &Value) -> Vec<String> {
    let label = name(case);
    let expect = &case["expect"];
    match run_case(case, Leg::Rust, expect["replaced"].as_bool()) {
        Err(failure) => vec![format!("{label}: {failure}")],
        Ok(run) => {
            let mut failures: Vec<String> = run
                .failures
                .into_iter()
                .map(|failure| format!("{label}: {failure}"))
                .collect();
            if let Some(pending) = expect["row_pending"].as_bool()
                && run.snapshot["restart_recovery_pending"] != json!(pending)
            {
                failures.push(format!(
                    "{label}: the row reports restart_recovery_pending {pending}: {}",
                    run.snapshot["restart_recovery_pending"]
                ));
            }
            for table in expect["unchanged"].as_array().into_iter().flatten() {
                let table = table.as_str().unwrap_or_default();
                let (before, after) =
                    (&run.seeded["tables"][table], &run.snapshot["tables"][table]);
                if before != after {
                    failures.push(format!(
                        "{label}: {table} is unchanged\n  seeded:   {before}\n  observed: {after}"
                    ));
                }
            }
            let corpus = cases();
            for (table, recorded_case) in expect["as_recorded"].as_object().into_iter().flatten() {
                let recorded_case = recorded_case.as_str().unwrap_or_default();
                let recorded = corpus
                    .iter()
                    .find(|other| name(other) == recorded_case)
                    .map_or(Value::Null, |other| {
                        rust_leg_expected(other)["tables"][table].clone()
                    });
                let observed = &run.snapshot["tables"][table];
                if recorded.is_null() || &recorded != observed {
                    failures.push(format!(
                        "{label}: {table} is as {recorded_case} recorded it\n  recorded: \
                         {recorded}\n  observed: {observed}"
                    ));
                }
            }
            for seam in ["transport", "acks"] {
                for boots in ["first_boot", "later_boots"] {
                    let expected = &expect[seam][boots];
                    if expected.is_null() {
                        continue;
                    }
                    let wanted = sorted(expected.as_array().cloned().unwrap_or_default());
                    let observed = &run.seams[seam][boots];
                    if &wanted != observed {
                        failures.push(format!(
                            "{label}: {seam} of the {boots} is {wanted}: {observed}"
                        ));
                    }
                }
            }
            let live_wake = &expect["live_wake"];
            if !live_wake["first_boot"].is_null() {
                let wanted = sorted(
                    live_wake["first_boot"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                );
                let observed = &run.seams["live_wake_first_boot"];
                if &wanted != observed {
                    failures.push(format!(
                        "{label}: the sessions holding a live-wake variable when the first \
                         worker's readiness op ran are {wanted}: {observed}"
                    ));
                }
            }
            if !live_wake["end"].is_null() {
                let wanted = sorted(live_wake["end"].as_array().cloned().unwrap_or_default());
                let observed = &run.snapshot["live_wake"];
                if &wanted != observed {
                    failures.push(format!(
                        "{label}: the sessions holding a live-wake variable at the end are \
                         {wanted}: {observed}"
                    ));
                }
            }
            let subscribers = &expect["subscribers"];
            for (moment, observed) in [
                ("first_boot", &run.seams["subscribers_first_boot"]),
                ("end", &run.snapshot["subscribers"]),
            ] {
                if subscribers[moment].is_null() {
                    continue;
                }
                let wanted = sorted(subscribers[moment].as_array().cloned().unwrap_or_default());
                let observed = observed
                    .as_array()
                    .map_or_else(|| observed.clone(), |rows| sorted(rows.clone()));
                if wanted != observed {
                    failures.push(format!(
                        "{label}: the completion subscriber rows at the {moment} are {wanted}: \
                         {observed}"
                    ));
                }
            }
            failures
        }
    }
}

/// A case's test name: its corpus name as a Rust identifier.
fn test_name(case: &Value) -> String {
    name(case).replace('-', "_")
}

/// Runs the case whose test is `test`, unless `RECOVERY_CRASH_POINT_CASES` leaves it out.
fn replay_case(test: &str, replay: impl Fn(&Value) -> Vec<String>) {
    let Some(_url) = test_hub() else { return };
    let selected = selected_cases();
    let Some(case) = selected.iter().find(|case| test_name(case) == test) else {
        return;
    };
    let failures = replay(case);
    assert!(
        failures.is_empty(),
        "{} case failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// One module of tests, one test per listed case, and the list itself as `CASES`.
macro_rules! case_tests {
    ($(#[$doc:meta])* $module:ident, $replay:expr, [$($case:ident),+ $(,)?]) => {
        $(#[$doc])*
        mod $module {
            use super::*;

            pub(super) const CASES: &[&str] = &[$(stringify!($case)),+];

            $(
                #[test]
                fn $case() {
                    replay_case(stringify!($case), $replay);
                }
            )+
        }
    };
}

case_tests!(
    /// Every two-leg case whose needs the Rust leg provides ends on the Rust leg as the Python leg
    /// recorded it.
    rust_leg_matches_the_recorded_end_state,
    |case| replay_recorded(case, Leg::Rust),
    [
        barrier_empty_kill_before_drain,
        barrier_empty_kill_before_ready,
        barrier_residue_replayed,
        barrier_live_envelope_left_to_periodic_drain,
        barrier_timed_out_active_run_fenced,
        barrier_timed_out_kill_before_classification,
        barrier_timed_out_kill_before_ready,
        barrier_timed_out_terminal_run_settled,
        communications_empty_kill_before_start,
        sessions_stale_no_terminal_kill_before_reconciliation,
        sessions_stale_no_terminal_kill_before_ready,
        sessions_excluded_by_barrier,
        sessions_stale_with_terminal_idled,
        handoff_nothing_staged_kill_before_resume,
        handoff_nothing_staged_kill_before_ready,
        handoff_dead_dispatch_redelivered,
        wake_no_undelivered_kill_before_open,
        wake_no_undelivered_kill_before_ready,
        wake_undelivered_replayed,
        wake_turn_end_idles_excluded_session,
        feedback_orphan_kill_before_mark,
        feedback_orphan_kill_before_ready,
        dream_orphan_kill_before_reconcile,
        dream_orphan_kill_before_ready,
        worktree_deleting_kill_before_recovery,
        worktree_deleting_kill_before_ready,
        agent_run_no_terminal_kill_before_reconciliation,
        agent_run_no_terminal_kill_before_ready,
        agent_run_fenced_kept,
        agent_run_with_terminal_refreshed,
        sandbox_nothing_orphaned_kill_before_reaping,
        sandbox_nothing_orphaned_kill_before_ready,
        completion_no_subscribers_kill_before_recovery,
        completion_no_subscribers_kill_before_ready_case,
        completion_subscriber_notified,
        monitor_stale_pending_kill_before_startup,
        monitor_stale_pending_kill_before_ready,
        monitor_cleanup_raises_recovery_completes,
        pipeline_running_kill_before_recovery,
        pipeline_running_kill_before_ready,
        pipeline_interrupted_kill_before_delivery,
        pipeline_delivered_kill_before_ready,
        completion_no_live_transport_notification_persisted,
        drain_kill_before_sigterm,
        drain_kill_after_admission_close,
        drain_kill_during_delivery_finalizers,
    ]
);

case_tests!(
    /// Every Rust-only case meets its authored `expect`: the raising slot is isolated and the slots
    /// after it run with the inputs the failure leaves.
    rust_leg_isolates_a_raising_step,
    replay_expect,
    [
        barrier_drain_raises_later_slots_run,
        barrier_classification_raises_later_slots_run,
        sessions_unsafe_barrier_keeps_active,
        session_step_raises_later_slots_run,
        barrier_drain_raises_session_step_idles_nothing,
        barrier_drain_raises_wake_slot_withheld,
        barrier_lookup_fails_once_replacement_wakes_case,
        barrier_classification_raises_pipelines_wait,
        agent_run_raises_pipelines_still_recover,
        barrier_unclassified_run_monitor_skips,
        barrier_lookup_failed_run_and_child_session_unchanged,
        barrier_queued_run_left_alone,
        barrier_drain_raises_once_replacement_delivers,
        barrier_drain_raises_once_no_live_transport_persists,
    ]
);

#[test]
fn recovery_replays_do_not_launch_the_retired_python_runner() {
    // Check the fixture wiring without starting the retired runner.
    let source = include_str!("recovery_crash_points.rs");
    assert!(
        !source.contains(concat!("python_serve", "(")),
        "recovery replay still calls the retired Python serve fixture"
    );
}

/// Each corpus case has exactly one test in its replay list, and the Rust leg replays every case
/// recorded on the Python leg.
#[test]
fn every_case_leg_has_its_own_test() {
    let cases = cases();
    let assert_listed = |leg: &str, listed: &[&str], covers: &dyn Fn(&Value) -> bool| {
        let mut listed: Vec<String> = listed.iter().map(|test| (*test).to_owned()).collect();
        let mut recorded: Vec<String> = cases
            .iter()
            .filter(|case| covers(case))
            .map(test_name)
            .collect();
        listed.sort();
        recorded.sort();
        assert_eq!(
            listed, recorded,
            "{leg} lists each matching corpus case once"
        );
    };
    let recorded_only = |case: &Value| {
        has_leg(case, Leg::Python) && !(has_leg(case, Leg::Rust) && rust_leg_serves(case))
    };
    assert_listed("recorded-only cases", &[], &recorded_only);
    assert_listed(
        "rust_leg_matches_the_recorded_end_state",
        rust_leg_matches_the_recorded_end_state::CASES,
        &|case| has_leg(case, Leg::Python) && has_leg(case, Leg::Rust) && rust_leg_serves(case),
    );
    assert_listed(
        "rust_leg_isolates_a_raising_step",
        rust_leg_isolates_a_raising_step::CASES,
        &rust_only,
    );
}

/// Every filled slot with a worker op has a two-leg, empty-needs case killed before it, and one
/// with the same seed killed before readiness.
#[test]
fn every_filled_slot_has_empty_needs_kill_cases() {
    let order = read_json(ORDER);
    let cases = cases();
    let candidates: Vec<&Value> = cases
        .iter()
        .filter(|case| has_leg(case, Leg::Python) && has_leg(case, Leg::Rust))
        .filter(|case| needs_nothing(case))
        .collect();
    let filled: Vec<&str> = order["order"]
        .as_array()
        .expect("the order lists its slots")
        .iter()
        .filter(|slot| slot["filled"] == json!(true) && slot["op"].is_string())
        .filter_map(|slot| slot["slot"].as_str())
        .collect();
    assert!(!filled.is_empty(), "the order fills a slot");
    for slot in filled {
        let before_slot: Vec<&&Value> = candidates
            .iter()
            .filter(|case| kills_before(case, slot))
            .collect();
        assert!(
            !before_slot.is_empty(),
            "a case is killed before the filled slot {slot}"
        );
        if slot == READY_SLOT {
            continue;
        }
        assert!(
            before_slot.iter().any(|killed| {
                candidates
                    .iter()
                    .any(|other| kills_before(other, READY_SLOT) && other["seed"] == killed["seed"])
            }),
            "a case with the seed of a kill before {slot} is killed before {READY_SLOT}"
        );
    }
}

/// Every case a later chunk owns stays out of the corpus, is killed before a slot the order
/// contract lists, and belongs to the chunk that owns the terminal host. Checkpoint 3 is the
/// cases the corpus records plus those owned later.
#[test]
fn later_chunk_cases_are_owned_and_not_in_the_corpus() {
    let order = read_json(ORDER);
    let slots: Vec<&str> = order["order"]
        .as_array()
        .expect("the order lists its slots")
        .iter()
        .filter_map(|slot| slot["slot"].as_str())
        .collect();
    let terminal_owner = NEED_OWNERS
        .iter()
        .find(|(need, _owner)| *need == "terminal_host")
        .map(|(_need, owner)| *owner)
        .expect("the terminal host need has an owner");
    let cases = cases();
    for owned in &OWNED_LATER {
        assert!(
            !cases.iter().any(|case| name(case) == owned.case),
            "{}: a case a later chunk owns is not in the corpus",
            owned.case
        );
        assert!(
            slots.contains(&owned.slot),
            "{}: the slot {} is in the order contract",
            owned.case,
            owned.slot
        );
        assert_eq!(
            owned.owner, terminal_owner,
            "{}: the chunk that owns the terminal host owns the case",
            owned.case
        );
    }
    let recorded = cases.iter().filter(|case| case["cp"] == json!(3)).count();
    let owned = OWNED_LATER
        .iter()
        .filter(|owned| owned.checkpoint == 3)
        .count();
    assert_eq!(
        recorded + owned,
        CHECKPOINT_3_CASES,
        "checkpoint 3 is {recorded} recorded plus {owned} owned later"
    );
}

/// The stop points a stop-kill case is killed at: before any SIGTERM, after Python's HTTP admission
/// close, and inside the terminal delivery finalizers.
const STOP_POINTS: [&str; 3] = [
    BEFORE_SIGTERM,
    "admission_closed",
    "terminal_delivery_finalizers",
];

/// Every stop point has a stop-kill case, and each such case runs on both legs with needs the Rust
/// leg provides, so the Rust leg replays the end state the full runner recorded.
#[test]
fn every_stop_point_has_a_stop_kill_case_on_both_legs() {
    let cases = cases();
    let stop_kills: Vec<&Value> = cases
        .iter()
        .filter(|case| point_kind(case) == STOP_KILL)
        .collect();
    for point in STOP_POINTS {
        assert!(
            stop_kills.iter().any(|case| point_step(case) == point),
            "a stop-kill case is killed at {point}"
        );
    }
    for case in stop_kills {
        let label = name(case);
        assert!(
            STOP_POINTS.contains(&point_step(case)),
            "{label} is killed at a known stop point: {}",
            point_step(case)
        );
        assert!(
            has_leg(case, Leg::Python) && has_leg(case, Leg::Rust) && rust_leg_serves(case),
            "{label} runs on both legs with needs the Rust leg provides"
        );
    }
}

/// The drain and the classification each have a Rust-only case that raises there.
#[test]
fn every_consuming_slot_has_a_rust_only_raise_case() {
    let cases = cases();
    for slot in BARRIER_SLOTS {
        assert!(
            cases.iter().any(|case| rust_only(case)
                && point_kind(case) == "raise"
                && point_step(case) == slot),
            "a Rust-only case raises in {slot}"
        );
    }
}

fn sweepable(run: &Value) -> bool {
    let metadata = &run["resume_metadata"];
    run["status"] == json!("pending")
        && run["age_minutes"]
            .as_u64()
            .is_some_and(|age| age >= SWEEPABLE_AGE_MINUTES)
        && run["terminal"].is_null()
        && run["agent_name"] == json!(SYNTHETIC_AGENT)
        && RESUME_KEYS.iter().all(|key| metadata.get(key).is_none())
}

/// Every Rust-only case that raises in the drain or the classification or fails a run lookup,
/// except a `once` case, seeds a run the normal monitor's startup cleanup would sweep and asserts
/// its table unchanged. The positive control proves the seed is one the monitor sweeps: the
/// two-leg case killed before the monitor seeds such a run, and Python's recorded end state has
/// it at `error`.
#[test]
fn every_barrier_raise_case_seeds_a_sweepable_pending_run() {
    let cases = cases();
    let control = cases
        .iter()
        .find(|case| name(case) == MONITOR_CONTROL)
        .unwrap_or_else(|| panic!("the corpus has the positive control {MONITOR_CONTROL}"));
    assert!(
        has_leg(control, Leg::Python) && has_leg(control, Leg::Rust),
        "the positive control {MONITOR_CONTROL} has both legs"
    );
    let control_runs = control["seed"]["runs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let swept: Vec<&Value> = control_runs.iter().filter(|run| sweepable(run)).collect();
    assert!(
        !swept.is_empty(),
        "the positive control {MONITOR_CONTROL} seeds a sweepable stale pending run: \
         {control_runs:?}"
    );
    let recorded = control["expected"]["tables"]["agent_runs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for run in swept {
        assert!(
            recorded
                .iter()
                .any(|row| row["label"] == run["label"] && row["status"] == json!("error")),
            "the positive control {MONITOR_CONTROL} recorded {} at error: {recorded:?}",
            run["label"]
        );
    }
    let raising: Vec<&Value> = cases
        .iter()
        .filter(|case| rust_only(case) && (raises_in_barrier(case) || fails_run_lookup(case)))
        .filter(|case| !is_once(case))
        .collect();
    assert!(!raising.is_empty(), "the corpus has barrier raise cases");
    for case in raising {
        let label = name(case);
        let runs = case["seed"]["runs"].as_array().cloned().unwrap_or_default();
        assert!(
            runs.iter().any(sweepable),
            "{label} seeds a sweepable stale pending run: {runs:?}"
        );
        assert!(
            case["expect"]["unchanged"]
                .as_array()
                .is_some_and(|tables| tables.contains(&json!("agent_runs"))),
            "{label} asserts agent_runs unchanged"
        );
    }
}

/// Every Rust-only case whose barrier is incomplete expects the worker replaced, and every other
/// Rust-only case expects it kept.
#[test]
fn every_barrier_incomplete_case_expects_a_replacement() {
    for case in cases().iter().filter(|case| rust_only(case)) {
        let incomplete = raises_in_barrier(case) || fails_run_lookup(case);
        assert_eq!(
            case["expect"]["replaced"],
            json!(incomplete),
            "{} expects replaced: {incomplete}",
            name(case)
        );
    }
}

/// Every Rust-only case whose sessions read an idle, empty composer names in `control` a two-leg
/// case with the same session seed whose recorded end state has each run's child session idle,
/// which proves the seed reaches the turn-end idle the case withholds, and asserts its sessions
/// unchanged.
#[test]
fn every_hold_case_names_an_idling_control() {
    let cases = cases();
    let holding: Vec<&Value> = cases
        .iter()
        .filter(|case| rust_only(case) && case["probe"] == json!("idle_empty"))
        .collect();
    assert!(!holding.is_empty(), "the corpus has turn-end hold cases");
    for case in holding {
        let label = name(case);
        let control_name = case["control"].as_str().unwrap_or_default();
        let control = cases
            .iter()
            .find(|other| name(other) == control_name)
            .unwrap_or_else(|| panic!("{label} names a control case: {control_name:?}"));
        assert!(
            has_leg(control, Leg::Python) && has_leg(control, Leg::Rust),
            "{label}: the control {control_name} has both legs"
        );
        assert_eq!(
            case["seed"]["sessions"], control["seed"]["sessions"],
            "{label}: the control {control_name} seeds the same sessions"
        );
        let recorded = control["expected"]["tables"]["sessions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let children = case["seed"]["sessions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let children: Vec<&Value> = children
            .iter()
            .filter(|session| !session["run"].is_null())
            .collect();
        assert!(!children.is_empty(), "{label} seeds a run's child session");
        for child in children {
            assert!(
                recorded
                    .iter()
                    .any(|row| row["label"] == child["label"] && row["status"] == json!("idle")),
                "{label}: the control {control_name} recorded {} idle: {recorded:?}",
                child["label"]
            );
        }
        assert!(
            case["expect"]["unchanged"]
                .as_array()
                .is_some_and(|tables| tables.contains(&json!("sessions"))),
            "{label} asserts sessions unchanged"
        );
    }
}

/// Every case whose lookup failure repeats in every attempt keeps the row pending, and every
/// Rust-only case with no raise and no lookup failure opens readiness. A `once` case of either
/// kind is left to the replacement check.
#[test]
fn every_lookup_failure_case_keeps_the_row_pending() {
    let cases = cases();
    let failing: Vec<&Value> = cases
        .iter()
        .filter(|case| fails_run_lookup(case) && !is_once(case))
        .collect();
    assert!(!failing.is_empty(), "the corpus has lookup-failure cases");
    for case in failing {
        assert_eq!(
            case["expect"]["row_pending"],
            json!(true),
            "{}: a repeating lookup failure keeps the row pending",
            name(case)
        );
    }
    let quiet: Vec<&Value> = cases
        .iter()
        .filter(|case| rust_only(case) && !matches!(point_kind(case), "raise" | "fail_run_lookup"))
        .collect();
    assert!(
        !quiet.is_empty(),
        "the corpus has a Rust-only case with no failure"
    );
    for case in quiet {
        assert_eq!(
            case["expect"]["row_pending"],
            json!(false),
            "{}: with no failure the row opens readiness",
            name(case)
        );
    }
}

/// Every case whose lookup failure or raise fails only its first attempt records the wake seams
/// and expects the replacement to reach readiness, with nothing sent, acknowledged or persisted
/// as a live wake by the failed attempt and a send, its acknowledgement and its live-wake variable
/// from the replacement for at least one seeded session. A seeded completion subscriber is still
/// present when the failed attempt's readiness op runs, and the replacement removes it. A case
/// that declares it characterizes the no-live-transport path is checked against what it holds
/// instead, and only such a case is left out of the delivery check.
#[test]
fn every_once_case_expects_a_replacement_and_a_delivery() {
    let cases = cases();
    let characterizing: Vec<&Value> = cases
        .iter()
        .filter(|case| characterizes_no_live_transport(case))
        .collect();
    assert!(
        !characterizing.is_empty(),
        "the corpus characterizes the {NO_LIVE_TRANSPORT} path"
    );
    for case in characterizing {
        assert_holds_the_no_live_transport_end_state(case, &cases);
    }
    let once: Vec<&Value> = cases
        .iter()
        .filter(|case| matches!(point_kind(case), "raise" | "fail_run_lookup") && is_once(case))
        .filter(|case| !characterizes_no_live_transport(case))
        .collect();
    for kind in ["raise", "fail_run_lookup"] {
        assert!(
            once.iter().any(|case| point_kind(case) == kind),
            "the corpus has a once {kind} case"
        );
    }
    let empty = json!([]);
    for case in once {
        let label = name(case);
        let expect = &case["expect"];
        assert_eq!(
            case["transport"],
            json!("record"),
            "{label} records the transport"
        );
        assert_eq!(
            expect["replaced"],
            json!(true),
            "{label} expects a replacement"
        );
        assert_eq!(
            expect["row_pending"],
            json!(false),
            "{label} expects readiness"
        );
        assert_eq!(
            expect["transport"]["first_boot"], empty,
            "{label}: no send in attempt 1"
        );
        assert_eq!(
            expect["acks"]["first_boot"], empty,
            "{label}: no ack in attempt 1"
        );
        assert_eq!(
            expect["live_wake"]["first_boot"], empty,
            "{label}: no live wake in attempt 1"
        );
        let seeded: Vec<&Value> = case["seed"]["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|session| &session["label"])
            .collect();
        let sent = expect["transport"]["later_boots"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!sent.is_empty(), "{label}: the replacement sends a wake");
        for session in &sent {
            assert!(
                seeded.contains(&session),
                "{label}: {session} is a seeded session"
            );
            let ack = json!({"ack": "live_wake", "session": session});
            assert!(
                expect["acks"]["later_boots"]
                    .as_array()
                    .is_some_and(|acks| acks.contains(&ack)),
                "{label}: the replacement acknowledges the wake to {session}"
            );
            assert!(
                expect["live_wake"]["end"]
                    .as_array()
                    .is_some_and(|ends| ends.contains(session)),
                "{label}: {session} holds a live-wake variable at the end"
            );
        }
        let subscribers = case["seed"]["subscribers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for subscriber in &subscribers {
            let row = json!({"completion": subscriber["run"], "session": subscriber["session"]});
            let removed = json!({
                "ack": "subscriber_removed",
                "completion": subscriber["run"],
                "sessions": [subscriber["session"]],
            });
            assert!(
                expect["acks"]["later_boots"]
                    .as_array()
                    .is_some_and(|acks| acks.contains(&removed)),
                "{label}: the replacement removes the subscriber {row}"
            );
            assert!(
                expect["subscribers"]["first_boot"]
                    .as_array()
                    .is_some_and(|rows| rows.contains(&row)),
                "{label}: the subscriber {row} is present when attempt 1 ends"
            );
            assert!(
                expect["subscribers"]["end"]
                    .as_array()
                    .is_some_and(|rows| !rows.contains(&row)),
                "{label}: the subscriber {row} is gone at the end"
            );
        }
    }
}

/// What a case that characterizes the no-live-transport path holds in place of a delivery. It
/// gives its reason and fails only its first attempt. It records no transport and expects no
/// send, acknowledgement or live wake. It seeds a completion subscriber and no wake-requested
/// message, and expects the replacement to reach readiness. It takes its subscriber and
/// notification rows from the Rust-leg end state of one two-leg case with the same seed. Both legs
/// of that case expect one notification per subscriber that asks for no wake. The Python
/// recording has each subscriber row gone, and the Rust leg, whose `rust_leg` gives its reason,
/// expects each row kept.
fn assert_holds_the_no_live_transport_end_state(case: &Value, cases: &[Value]) {
    let label = name(case);
    let expect = &case["expect"];
    assert!(
        case["characterizes"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty()),
        "{label} gives the reason it characterizes the {NO_LIVE_TRANSPORT} path"
    );
    assert!(
        matches!(point_kind(case), "raise" | "fail_run_lookup") && is_once(case),
        "{label} fails only its first attempt"
    );
    assert!(
        case["transport"].is_null(),
        "{label} records no transport: {}",
        case["transport"]
    );
    for seam in ["transport", "acks", "live_wake"] {
        assert!(
            expect[seam].is_null(),
            "{label} expects no {seam}: {}",
            expect[seam]
        );
    }
    assert_eq!(
        expect["replaced"],
        json!(true),
        "{label} expects a replacement"
    );
    assert_eq!(
        expect["row_pending"],
        json!(false),
        "{label} expects readiness"
    );
    let messages = case["seed"]["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !messages
            .iter()
            .any(|message| message["wake_requested"] == json!(true)),
        "{label} seeds no wake-requested message: {messages:?}"
    );
    let subscribers = case["seed"]["subscribers"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !subscribers.is_empty(),
        "{label} seeds a completion subscriber"
    );
    let control_name = expect["as_recorded"]["completion_subscribers"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        expect["as_recorded"]["completion_notifications"],
        json!(control_name),
        "{label} takes its subscriber and notification rows from one recorded case"
    );
    let control = cases
        .iter()
        .find(|other| name(other) == control_name)
        .unwrap_or_else(|| panic!("{label} names a recorded case: {control_name:?}"));
    assert!(
        has_leg(control, Leg::Python) && has_leg(control, Leg::Rust),
        "{label}: the recorded case {control_name} has both legs"
    );
    assert!(
        control["transport"].is_null(),
        "{label}: the recorded case {control_name} records no transport"
    );
    assert_eq!(
        control["seed"], case["seed"],
        "{label}: the recorded case {control_name} seeds the same rows"
    );
    assert!(
        control["rust_leg"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty()),
        "{label}: {control_name} gives the reason its Rust leg differs from the recording"
    );
    let recorded = control["expected"]["tables"].clone();
    let native = rust_leg_expected(control)["tables"].clone();
    for (leg, tables) in [(Leg::Python, &recorded), (Leg::Rust, &native)] {
        let leg_name = leg.name();
        assert!(
            tables["completion_subscribers"].is_array(),
            "{label}: {control_name} expects subscriber rows on the {leg_name} leg"
        );
        let rows = tables["completion_subscribers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let notifications = tables["completion_notifications"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for subscriber in &subscribers {
            let row = json!({"completion": subscriber["run"], "session": subscriber["session"]});
            // The full runner removes the row; the worker keeps it for a later startup pass.
            let kept = leg == Leg::Rust;
            assert_eq!(
                rows.contains(&row),
                kept,
                "{label}: on the {leg_name} leg {control_name} expects the subscriber {row} \
                 kept: {kept}, rows {rows:?}"
            );
            let persisted: Vec<&Value> = notifications
                .iter()
                .filter(|notice| {
                    notice["session"] == subscriber["session"]
                        && notice["completion"] == subscriber["run"]
                })
                .collect();
            assert_eq!(
                persisted,
                [&json!({
                    "session": subscriber["session"],
                    "completion": subscriber["run"],
                    "wake_requested": false,
                })],
                "{label}: on the {leg_name} leg {control_name} expects one notification for \
                 {row}, with no wake request"
            );
        }
    }
}

/// Every residue envelope lies at least an hour before seeding, every live one a day after it,
/// and every envelope the drain could replay carries the response capability.
#[test]
fn seeded_envelopes_follow_the_horizon_rule() {
    for case in cases() {
        for envelope in case["seed"]["envelopes"].as_array().into_iter().flatten() {
            let label = format!("{} / {}", name(&case), envelope["label"]);
            let offset = envelope["offset_ms"].as_i64().expect("an envelope offset");
            match envelope["kind"].as_str() {
                Some("residue") => assert!(
                    offset <= -RESIDUE_BEFORE_MS,
                    "{label}: a residue envelope lies an hour before seeding: {offset}"
                ),
                Some("live") => assert!(
                    offset >= LIVE_AFTER_MS && envelope["marker"].is_null(),
                    "{label}: a live envelope lies a day after seeding, with no marker: {offset}"
                ),
                other => panic!("{label}: unknown envelope kind {other:?}"),
            }
            assert_eq!(
                envelope["response_capability"],
                json!(CAPABILITY),
                "{label}: a replayable envelope carries the response capability"
            );
        }
    }
}

/// Every need is one whose owner `NEED_OWNERS` names: the hook route, the hook manager, the
/// terminal host and the periodic drain.
#[test]
fn every_need_names_its_owner() {
    for case in cases() {
        for need in case["needs"].as_array().into_iter().flatten() {
            let need = need.as_str().unwrap_or_default();
            assert!(
                NEED_OWNERS.iter().any(|(known, _owner)| *known == need),
                "{}: the need {need} names its owner",
                name(&case)
            );
        }
    }
}
