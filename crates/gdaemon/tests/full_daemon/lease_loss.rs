//! One timeline of a lost lease with the real worker: a call the worker already has, a call queued
//! behind it, calls sent after the loss, the worker's end and gdaemon's stop. The observer replaces
//! only the body of one worker op, so every call passes the shipped front door, queue and link.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext, processes_in_run};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::{
    ADMISSION_WAIT, GDAEMON, MACHINE_ID, PROJECT_ID, REPO_ROOT, SEED_PATH, admission_open,
    grant_headers, python_seed, rust_serve, test_hub, wait_for,
};

const BEFORE: &str = "27242000-0000-4000-8000-000000000001";
const ACCEPTED: &str = "27242000-0000-4000-8000-00000000000a";
const QUEUED: &str = "27242000-0000-4000-8000-00000000000b";
const AFTER_CUT: &str = "27242000-0000-4000-8000-00000000000c";
const AFTER_NOTICE: &str = "27242000-0000-4000-8000-00000000000d";
const POLL: Duration = Duration::from_millis(10);

/// Every call writes one row in one transaction on the worker's own database. The accepted call
/// holds its transaction open across the loss.
const OBSERVER: &str = r#"
import asyncio
import json
import os
import signal
import sys
import time
from pathlib import Path

import gobby

sys.path.insert(0, str(Path(gobby.__file__).resolve().parents[2]))
from gobby.worker import terminal_ops
from tests.e2e.service_lifecycle_bootstrap import main

ACCEPTED = "27242000-0000-4000-8000-00000000000a"
events = Path(os.environ["GOBBY_HOME"]) / "lease-loss-events.jsonl"


def note(event, session_id=None, **more):
    row = {"pid": os.getpid(), "ns": time.monotonic_ns(), "event": event, "call": session_id}
    with events.open("a") as log:
        log.write(json.dumps({**row, **more}) + "\n")


def write(database, session_id):
    try:
        with database.transaction() as conn:
            conn.execute("INSERT INTO lease_loss_probe.calls VALUES (%s, 'open')", (session_id,))
            if session_id == ACCEPTED:
                time.sleep(3)
            conn.execute(
                "UPDATE lease_loss_probe.calls SET stage = 'done' WHERE call = %s", (session_id,)
            )
    except BaseException as error:
        note("rolled back", session_id, error=type(error).__name__)
        raise
    note("committed", session_id)


async def release_composer(*, session_id, caller_session_id):
    note("frame", session_id)
    database = terminal_ops._runner().database
    try:
        await asyncio.to_thread(write, database, session_id)
    except asyncio.CancelledError:
        note("cancelled", session_id)
        raise
    note("answered", session_id)
    return session_id


terminal_ops.release_composer = release_composer
add_signal_handler = asyncio.SelectorEventLoop.add_signal_handler


def observed(self, sig, callback, *args):
    def run(*passed):
        if sig == signal.SIGTERM:
            note("sigterm")
        return callback(*passed)

    return add_signal_handler(self, sig, run, *args)


asyncio.SelectorEventLoop.add_signal_handler = observed
main()
"#;

/// Python owns the sessions routes by default, and its own release route never uses the worker op.
const NATIVE_SESSIONS: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def route(data):
    data.setdefault("front_door", {}).setdefault("routes", {})["sessions"] = "native"


update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", route)
"#;

fn route_native_sessions(context: &SeedContext<'_>) -> Result<(), String> {
    let output = Command::new(context.python)
        .arg("-c")
        .arg(NATIVE_SESSIONS)
        .arg(context.home)
        .current_dir(context.repo_root)
        .env_clear()
        .env("PATH", SEED_PATH)
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("run the route seed: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "the route seed exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

struct Answer {
    sent: Instant,
    answered: Instant,
    status: u16,
    body: String,
}

fn call(daemon: &FullDaemon, headers: &[(String, String)], session: &str) -> JoinHandle<Answer> {
    let url = format!(
        "{}/api/sessions/{session}/release-composer",
        daemon.front_door()
    );
    let headers = headers.to_vec();
    thread::spawn(move || {
        let mut request = agent().post(&url).timeout(Duration::from_secs(60));
        for (name, value) in &headers {
            request = request.set(name, value);
        }
        let sent = Instant::now();
        let response = request.call().unwrap_or_else(|error| {
            let reason = error.to_string();
            error
                .into_response()
                .unwrap_or_else(|| panic!("the front door answers {url}: {reason}"))
        });
        Answer {
            sent,
            answered: Instant::now(),
            status: response.status(),
            body: response.into_string().expect("the answer's body"),
        }
    })
}

/// When the process left and when its parent had reaped it, each within one poll.
fn watch(pid: u32) -> JoinHandle<(Instant, Instant)> {
    thread::spawn(move || {
        let mut exited = None;
        loop {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps answers");
            let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let now = Instant::now();
            if state.is_empty() {
                return (exited.unwrap_or(now), now);
            }
            if state.starts_with('Z') {
                exited.get_or_insert(now);
            }
            sleep(POLL);
        }
    })
}

fn events(home: &Path) -> Vec<Value> {
    fs::read_to_string(home.join("lease-loss-events.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("an observer line"))
        .collect()
}

fn seen(home: &Path, event: &str, call: &str) -> Option<i128> {
    events(home)
        .iter()
        .find(|row| row["event"] == event && row["call"] == call)
        .and_then(|row| row["ns"].as_i64())
        .map(i128::from)
}

/// Fixed phrases only: a raw body or log line may hold an address or a credential.
const BODY_CLASSES: [&str; 6] = [
    "Terminal manager not available",
    "backend_refused",
    "standby",
    "no_live_terminal",
    "ledger_unavailable",
    "self_release",
];
const LOG_CLASSES: [&str; 34] = [
    "composer release refused",
    "terminal_lookup_failed",
    "no_worker_attached",
    "not_sendable",
    "stop_begun_at_queue",
    "lease_lost_at_queue",
    "lease_replaced_at_queue",
    "handoff_in_flight",
    "queue_full",
    "exchange_not_open",
    "deadline_in_queue",
    "deadline_after_frame",
    "op_failed",
    "unknown_command",
    "worker_not_ready",
    "lease_lost_at_dispatch",
    "lease_replaced_at_dispatch",
    "caller_gone",
    "stop_begun_at_dispatch",
    "refused_by_worker",
    "stop_fence_up",
    "exchange_closed",
    "outcome_unknown",
    "backend lease lost",
    "lease not released",
    "lease release",
    "worker generation retired",
    "caller deadline",
    "driver ended",
    "worker readiness deadline elapsed",
    "worker admission sealed",
    "backend group cleanup",
    "panicked",
    "ERROR",
];

fn classes(text: &str, known: &[&'static str]) -> Vec<&'static str> {
    known
        .iter()
        .copied()
        .filter(|class| text.contains(class))
        .collect()
}

/// The known phrases of each daemon log line that has any, in log order.
fn log_classes(home: &Path) -> Vec<Vec<&'static str>> {
    fs::read_to_string(home.join("logs/daemon.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| classes(line, &LOG_CLASSES))
        .filter(|found| !found.is_empty())
        .collect()
}

/// The release reaches the worker only for a session with a terminal.
fn seed_terminals(db: &mut postgres::Client) {
    for session in [BEFORE, ACCEPTED, QUEUED, AFTER_CUT, AFTER_NOTICE] {
        db.batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{session}', 'lease-loss-{session}', '{MACHINE_ID}', 'claude',
                     '{PROJECT_ID}', 'active');
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, session_id)
             VALUES (gen_random_uuid(), 'native', 'gobby', 'pending', 'lease-loss-{session}',
                     '{MACHINE_ID}', '{PROJECT_ID}', '{session}')"
        ))
        .expect("seed a session with its terminal");
    }
}

fn lease_sessions(db: &mut postgres::Client) -> Vec<i32> {
    db.query(
        "SELECT pid FROM pg_stat_activity \
         WHERE datname = current_database() AND application_name LIKE 'gobby-lease-v1:%'",
        &[],
    )
    .expect("read the lease sessions")
    .iter()
    .map(|row| row.get(0))
    .collect()
}

#[test]
fn a_lost_lease_refuses_unsent_calls_and_leaves_no_worker() {
    let hub = test_hub().expect("DATABASE_URL is required for the lease loss timeline");
    let script_dir = tempfile::tempdir().expect("observer directory");
    let script = script_dir.path().join("lease_loss_observer.py");
    fs::write(&script, OBSERVER).expect("write the observer");
    let serve = rust_serve();
    let mut daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .environment(move |key| {
            if key == "DATABASE_URL" {
                Some(hub.clone())
            } else {
                std::env::var(key).ok()
            }
        })
        .serve_binary(&serve)
        .backend_script(script.to_str().expect("UTF-8 test path"))
        .ready_ceiling(ADMISSION_WAIT)
        .seed(|context| {
            let operator = python_seed(context)?;
            route_native_sessions(context)?;
            fs::write(context.home.join("lease-loss-dsn"), context.database_url)
                .map_err(|error| error.to_string())?;
            connect_readwrite_without_grant(context.database_url)
                .map_err(|error| error.to_string())?
                .batch_execute(
                    "CREATE SCHEMA lease_loss_probe;
                     CREATE TABLE lease_loss_probe.calls (call text PRIMARY KEY, stage text);
                     GRANT USAGE ON SCHEMA lease_loss_probe TO PUBLIC;
                     GRANT ALL ON lease_loss_probe.calls TO PUBLIC",
                )
                .map_err(|error| error.to_string())?;
            Ok(operator)
        })
        .start()
        .expect("start the full daemon");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let root = daemon.run_root().to_path_buf();
    let home = root.join("home");
    let url = fs::read_to_string(home.join("lease-loss-dsn")).expect("the run database");
    let mut db = connect_readwrite_without_grant(&url).expect("connect to the run database");
    seed_terminals(&mut db);
    let headers = grant_headers(&daemon);
    let daemon_pid = daemon.daemon_pid();
    let worker = daemon.current_worker_pid().expect("the running worker");

    // The control call: served whole. Its round trip also ties the worker's clock to this one.
    let before = call(&daemon, &headers, BEFORE).join().expect("the control");
    assert_eq!(before.status, 200, "before the loss: {}", before.body);
    let anchor_ns = seen(&home, "frame", BEFORE).expect("the control reached the worker");
    let half_trip = (before.answered - before.sent) / 2;
    let anchor = before.sent + half_trip;

    let lease = lease_sessions(&mut db);
    let accepted = call(&daemon, &headers, ACCEPTED);
    assert!(
        wait_for(|| seen(&home, "frame", ACCEPTED).is_some()),
        "the worker has the accepted call"
    );
    let noticed_frame = Instant::now();
    let queued = call(&daemon, &headers, QUEUED);
    sleep(Duration::from_millis(300));
    if queued.is_finished() {
        let accepted_finished = accepted.is_finished();
        let lease_now = lease_sessions(&mut db);
        let worker_now = daemon.current_worker_pid();
        let stages: Vec<(String, String)> = db
            .query("SELECT call, stage FROM lease_loss_probe.calls", &[])
            .expect("read the calls")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let frame_ns = seen(&home, "frame", ACCEPTED).expect("the accepted frame") - anchor_ns;
        let after_frame = |at: Instant| {
            at.saturating_duration_since(anchor).as_secs_f64() * 1e3 - frame_ns as f64 / 1e6
        };
        let answer = queued.join().ok().map(|answer| {
            json!({"status": answer.status, "body_classes": classes(&answer.body, &BODY_CLASSES),
                   "sent_ms": after_frame(answer.sent),
                   "answered_ms": after_frame(answer.answered)})
        });
        panic!(
            "the second call waits its turn; EARLY ANSWER (ms from the accepted frame) {:#}",
            json!({
                "second_call": answer,
                "frame_noticed_ms": after_frame(noticed_frame),
                "accepted_answered": accepted_finished,
                "committed_stages": stages,
                "worker": {"before": worker, "now": worker_now},
                "lease_sessions": {"before": lease, "now": lease_now},
                "worker_events": events(&home),
                "log_classes": log_classes(&home),
            })
        );
    }

    let gone = watch(worker);
    let cut = Instant::now();
    let ended = db
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND application_name LIKE 'gobby-lease-v1:%'",
            &[],
        )
        .expect("end the lease session");
    assert_eq!(ended.len(), 1, "one lease session is ended");
    let after_cut = call(&daemon, &headers, AFTER_CUT);
    let log = home.join("logs/daemon.log");
    assert!(
        wait_for(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("backend lease lost"))),
        "gdaemon reports the loss"
    );
    let noticed = Instant::now();
    let after_notice = call(&daemon, &headers, AFTER_NOTICE);

    let (exited, reaped) = gone.join().expect("the worker is watched");
    let answers = [
        (BEFORE, before),
        (ACCEPTED, accepted.join().expect("the accepted call")),
        (QUEUED, queued.join().expect("the queued call")),
        (AFTER_CUT, after_cut.join().expect("the call after the cut")),
        (
            AFTER_NOTICE,
            after_notice.join().expect("the call after the notice"),
        ),
    ];

    // gdaemon may start a new lifetime with its own worker. Its stop has to end that one too.
    let looked = Instant::now();
    let mut next = None;
    while next.is_none() && looked.elapsed() < Duration::from_secs(5) {
        next = daemon.current_worker_pid().filter(|pid| *pid != worker);
        sleep(POLL);
    }
    let next_gone = next.map(watch);
    let stop = Instant::now();
    daemon.request_stop().expect("SIGTERM to gdaemon");
    let status = daemon
        .wait_exit(Duration::from_secs(40))
        .expect("wait for gdaemon")
        .expect("gdaemon ends by itself");
    let daemon_gone = Instant::now();
    let next_times = next_gone.map(|watch| watch.join().expect("the next worker is watched"));

    let host = daemon.terminal_host_pid();
    let groups: Vec<u32> = [Some(daemon_pid), Some(worker), next]
        .into_iter()
        .flatten()
        .collect();
    let left: Vec<u32> = processes_in_run(&root, &groups)
        .into_iter()
        .filter(|pid| Some(*pid) != host)
        .collect();
    let rows: Vec<(String, String)> = db
        .query(
            "SELECT call, stage FROM lease_loss_probe.calls ORDER BY call",
            &[],
        )
        .expect("read the calls")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    drop(db);

    let millis = |at: Instant| -> f64 {
        if at >= cut {
            (at - cut).as_secs_f64() * 1e3
        } else {
            -(cut - at).as_secs_f64() * 1e3
        }
    };
    let noted = events(&home);
    let timeline: Vec<Value> = noted
        .iter()
        .map(|row| {
            let ns = i128::from(row["ns"].as_i64().expect("a clock value")) - anchor_ns;
            let mut row = row.clone();
            row["ms"] = json!(millis(anchor) + ns as f64 / 1e6);
            row
        })
        .collect();
    let calls: Vec<Value> = answers
        .iter()
        .map(|(session, answer)| {
            json!({"call": session, "sent_ms": millis(answer.sent),
                   "answered_ms": millis(answer.answered), "status": answer.status,
                   "body": answer.body})
        })
        .collect();
    println!(
        "LEASE LOSS TIMELINE (ms from the cut) {:#}",
        json!({
            "clock_error_ms": half_trip.as_secs_f64() * 1e3,
            "poll_ms": POLL.as_millis() as u64,
            "calls": calls,
            "worker_events": timeline,
            "log_classes": log_classes(&home),
            "loss_reported_ms": millis(noticed),
            "worker": {"pid": worker, "exited_ms": millis(exited), "reaped_ms": millis(reaped)},
            "next_worker": next_times.map(|(exited, reaped)| json!({
                "pid": next, "exited_ms": millis(exited), "reaped_ms": millis(reaped)})),
            "gdaemon": {"pid": daemon_pid, "stop_sent_ms": millis(stop),
                        "gone_ms": millis(daemon_gone), "status": status.to_string()},
            "rows": rows,
            "left_after_gdaemon": left,
        })
    );

    let reached: BTreeSet<&str> = noted
        .iter()
        .filter(|row| row["event"] == "frame")
        .filter_map(|row| row["call"].as_str())
        .collect();
    let report = daemon.teardown().expect("teardown");

    assert_eq!(
        reached,
        BTreeSet::from([BEFORE, ACCEPTED]),
        "only the calls sent before the loss reach a worker"
    );
    for (session, answer) in &answers[2..] {
        assert_eq!(answer.status, 503, "{session} is refused: {}", answer.body);
    }
    // gmcp resends a 503 whose body has status "unavailable"; the accepted call already ran.
    let body: Value = serde_json::from_str(&answers[1].1.body).expect("the accepted call's body");
    assert_ne!(body["status"], "unavailable", "{body}");
    let done = |call: &str| (call.to_owned(), "done".to_owned());
    assert_eq!(
        rows,
        [done(BEFORE), done(ACCEPTED)],
        "the accepted call's transaction is whole and no refused call wrote"
    );
    assert_eq!(left, Vec::<u32>::new(), "no worker outlives gdaemon");
    assert!(!report.processes_alive_at_drop);
    let all: Vec<u32> = groups.into_iter().chain(host).collect();
    assert_eq!(processes_in_run(&root, &all), Vec::<u32>::new());
}
