//! When Python's shutdown sequence begins after a stop's SIGTERM, the end of a stop whose lease is
//! lost in W2, and a stop that drains the terminal host.
//!
//! SIGTERM's time is bounded from below by gdaemon's `stop phase marker_written` line, logged just
//! before it is sent. The entry is the worker's `worker stop: shutdown entry` line. Both are timed
//! by when the polled logs show them, because the worker's log carries whole seconds.

use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::full_daemon::pid_alive;
use gobby_test_support::http_sender::post_json;
use serde_json::{Value, json};

use super::late_marker::write_restart_marker;
use super::{Drain, EXIT_WAIT, OPEN_WAIT, case, listener, node_dir, start, test_hub, wait_until};

/// What a test's failures equal when it has none.
const NONE: Vec<String> = Vec::new();

const WRITTEN: &str = "stop phase marker_written";
const ENTRY: &str = "worker stop: shutdown entry";
const BACK_ABORTED: &str = "BACK notice aborted";
/// Python's frame wait, which bounds the entry after SIGTERM.
const ENTRY_BOUND: Duration = Duration::from_secs(1);
/// A worker that waits its whole frame wait enters just past it. This is the allowance
/// `FRAME_LOCK_BOUND_SECONDS` in `tests/worker/test_worker_shutdown.py` adds to the same wait.
const ENTRY_SLACK: Duration = Duration::from_millis(200);
/// The delayed frame of the check's negative case, and the stalled frame of the bound's case.
const DELAYED_FRAME: Duration = Duration::from_millis(1500);
const STALLED_FRAME: Duration = Duration::from_secs(3);
/// The end of every committed stop, from its commit.
const TEARDOWN_END: Duration = Duration::from_millis(31_500);
const LOG_POLL: Duration = Duration::from_millis(2);

/// The text of every log file under the test home.
fn logs(home: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(home.join("logs")) else {
        return String::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .collect()
}

/// When the logs first showed each of `lines`, within `EXIT_WAIT`. `release_after` ends the park
/// that long after the first line was seen.
fn seen_at(
    drain: &Drain,
    lines: [&str; 2],
    release_after: Option<Duration>,
) -> Result<[Instant; 2], String> {
    let deadline = Instant::now() + EXIT_WAIT;
    let mut seen: [Option<Instant>; 2] = [None; 2];
    let mut release = release_after;
    while Instant::now() < deadline {
        let text = logs(&drain.home);
        let now = Instant::now();
        for (at, line) in seen.iter_mut().zip(lines) {
            if at.is_none() && text.contains(line) {
                *at = Some(now);
            }
        }
        if let (Some(written), Some(after)) = (seen[0], release)
            && now.duration_since(written) >= after
        {
            drain.release()?;
            release = None;
        }
        if let ([Some(first), Some(second)], None) = (seen, release) {
            return Ok([first, second]);
        }
        std::thread::sleep(LOG_POLL);
    }
    Err(format!(
        "the logs show {lines:?} within {EXIT_WAIT:?}: {seen:?}{}",
        drain.notes()
    ))
}

/// What is wrong with an entry `entered` after a SIGTERM sent no earlier than `written`.
fn entry_failure(written: Instant, entered: Instant, bound: Duration) -> Option<String> {
    let took = entered.saturating_duration_since(written);
    (took > bound).then(|| format!("shutdown was entered {took:?} after SIGTERM, over {bound:?}"))
}

/// A started Rust-leg drain parked in its BACK notice, or the start's failure.
fn parked(name: &str, drain: Value) -> (Drain, Vec<String>) {
    let spec = case(name, listener(), &["sessions", "session_inbox"], drain);
    let drain = start(&spec).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_parked("the BACK notice") {
        failures.push(failure);
    }
    (drain, failures)
}

fn post(drain: &Drain, path: &str) -> Result<(), String> {
    let url = format!("{}{path}", drain.daemon.front_door());
    let (status, body) = post_json(&url, Some(drain.daemon.operator_key()), &json!({}))
        .map_err(|error| format!("{path} answers: {error}"))?;
    if status == 200 {
        Ok(())
    } else {
        Err(format!("{path} is admitted: {status} {body}"))
    }
}

#[test]
fn healthy_rust_daemon_delivers_back_through_the_native_mailbox() {
    let Some(_url) = test_hub() else { return };
    let spec = case("native-back-notice", listener(), &[], json!({}));
    let drain = start(&spec).expect("start");
    let mut failures = Vec::new();
    match drain.wait_served() {
        Err(failure) => failures.push(failure),
        Ok(()) => match connect_readwrite_without_grant(&drain.database_url) {
            Err(error) => failures.push(format!("connect to the run database: {error:#}")),
            Ok(mut client) => {
                let delivered = wait_until(Duration::from_secs(10), || {
                    let seen = drain.frames().iter().any(|frame| {
                        frame["op"] == "submit_notice_wakes" || frame["op"] == "restart_notice"
                    });
                    seen && client
                        .query_one(
                            "SELECT count(*) FROM inter_session_messages
                         WHERE message_type = 'daemon_notice' AND content LIKE 'DAEMON BACK:%'",
                            &[],
                        )
                        .is_ok_and(|row| row.get::<_, i64>(0) == 1)
                });
                if !delivered {
                    failures.push("exactly one BACK reaches the listener's mailbox".into());
                }
                let frames = drain.frames();
                if !frames
                    .iter()
                    .any(|frame| frame["op"] == "submit_notice_wakes")
                    || frames.iter().any(|frame| frame["op"] == "restart_notice")
                {
                    failures
                        .push("BACK uses native mailbox delivery and the notice wake op".into());
                }
            }
        },
    }
    failures.extend(drain.teardown());
    assert_eq!(failures, NONE);
}

/// A `restart_notice` op is held in its send when an HTTP stop commits. The op gives its frame up
/// on SIGTERM, its caller gets that reply, and the shutdown is entered within one second. A restart
/// cannot commit here: its start proof waits for the frame the notice holds.
#[test]
fn r6_op_in_flight_at_sigterm_aborts_and_enters_within_one_second() {
    let Some(_url) = test_hub() else { return };
    let (mut drain, mut failures) = parked(
        "stop-entry-op-in-flight",
        json!({"park": {"step": "back_notice", "mode": "yield", "release": false}}),
    );
    if failures.is_empty() {
        let timed = post(&drain, "/api/admin/shutdown")
            .and_then(|()| seen_at(&drain, [WRITTEN, ENTRY], None));
        match timed {
            Ok([written, entered]) => {
                failures.extend(entry_failure(written, entered, ENTRY_BOUND));
            }
            Err(failure) => failures.push(failure),
        }
        if let Err(failure) = drain.wait_daemon_exit() {
            failures.push(failure);
        }
        if !logs(&drain.home).contains(BACK_ABORTED) {
            failures.push(format!("the notice's caller logs \"{BACK_ABORTED}\""));
        }
    }
    failures.extend(drain.teardown());
    assert_eq!(failures, NONE);
}

/// Runs a signal stop, under a restart marker, over a BACK op whose frame ignores the stop.
fn stalled(
    name: &str,
    frame: Duration,
    mut drain_spec: Value,
) -> (Drain, Vec<String>, Option<[Instant; 2]>) {
    drain_spec["park"] = json!({"step": "notice_op", "mode": "yield", "release": true});
    drain_spec["session_end"] = json!(true);
    let (drain, mut failures) = parked(name, drain_spec);
    let mut timed = None;
    if failures.is_empty() {
        let stopped = write_restart_marker(&drain.home)
            .and_then(|()| {
                drain
                    .daemon
                    .request_stop()
                    .map_err(|error| format!("request_stop: {error}"))
            })
            .and_then(|()| seen_at(&drain, [WRITTEN, ENTRY], Some(frame)));
        match stopped {
            Ok(at) => timed = Some(at),
            Err(failure) => failures.push(failure),
        }
    }
    (drain, failures, timed)
}

#[test]
fn stalled_frame_past_one_second_still_sends_hold_and_session_end() {
    let Some(_url) = test_hub() else { return };
    let (mut drain, mut failures, timed) = stalled("stop-entry-stalled", STALLED_FRAME, json!({}));
    if let Some([written, entered]) = timed {
        failures.extend(entry_failure(written, entered, ENTRY_BOUND + ENTRY_SLACK));
        let first = drain
            .drain_events()
            .first()
            .map(|event| event["pid"].clone());
        // A signal stop takes no intent from the marker: gdaemon exits (`stop_end`).
        if let Err(failure) = drain.wait_daemon_exit() {
            failures.push(failure);
        }
        let events: Vec<String> = drain
            .drain_events()
            .iter()
            .filter(|event| Some(&event["pid"]) == first.as_ref())
            .filter_map(|event| event["event"].as_str().map(str::to_owned))
            .collect();
        if events != ["signal", "shutdown", "session_end", "exit"] {
            failures.push(format!(
                "SESSION_END is fired before the worker exits: {events:?}"
            ));
        }
        match drain.snapshot() {
            Ok(snapshot) => {
                let holds = snapshot["tables"]["session_inbox"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["label"] == json!("listener")))
                    .and_then(|row| row["daemon_hold"].as_u64());
                if holds != Some(1) {
                    failures.push(format!("the listener holds one hold notice: {holds:?}"));
                }
            }
            Err(failure) => failures.push(failure),
        }
    }
    failures.extend(drain.teardown());
    assert_eq!(failures, NONE);
}

/// The same check over a worker whose frame wait outlasts a 1.5 s frame reports a failure.
#[test]
fn delayed_frame_entry_check_can_fail() {
    let Some(_url) = test_hub() else { return };
    let (drain, mut failures, timed) = stalled(
        "stop-entry-delayed",
        DELAYED_FRAME,
        json!({"frame_wait": 3.0}),
    );
    if let Some([written, entered]) = timed
        && entry_failure(written, entered, ENTRY_BOUND + ENTRY_SLACK).is_none()
    {
        failures.push(format!(
            "the entry check reports a frame delayed {DELAYED_FRAME:?}: entered {:?} after SIGTERM",
            entered.saturating_duration_since(written)
        ));
    }
    failures.extend(drain.teardown());
    assert_eq!(failures, NONE);
}

/// The lease's hub session is terminated in W2, while the worker runs its Stop-hook grace. The
/// stop still ends by its teardown end: the release does not wait for the lost session.
#[test]
fn lease_lost_during_stop_still_exits_inside_budget() {
    let Some(_url) = test_hub() else { return };
    let spec = case(
        "stop-lease-lost",
        listener(),
        &["sessions", "session_inbox"],
        json!({}),
    );
    let mut drain = start(&spec).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
    } else if let Err(failure) = lose_lease(&mut drain, &mut failures) {
        failures.push(failure);
    }
    failures.extend(drain.teardown());
    assert_eq!(failures, NONE);
}

fn lose_lease(drain: &mut Drain, failures: &mut Vec<String>) -> Result<(), String> {
    let mut client = connect_readwrite_without_grant(&drain.database_url)
        .map_err(|error| format!("connect to the run database: {error:#}"))?;
    let began = Instant::now();
    post(drain, "/api/admin/shutdown")?;
    seen_at(drain, [WRITTEN, WRITTEN], None)?;
    let ended = client
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND application_name LIKE 'gobby-lease-v1:%'",
            &[],
        )
        .map_err(|error| format!("terminate the lease session: {error}"))?;
    if ended.len() != 1 {
        failures.push(format!("one lease session is ended: {}", ended.len()));
    }
    if logs(&drain.home).contains("stop phase worker_terminated") {
        failures.push("the lease was lost after W2 had ended".to_owned());
    }
    drain.wait_daemon_exit()?;
    let took = began.elapsed();
    if took > TEARDOWN_END {
        failures.push(format!("the stop ends within {TEARDOWN_END:?}: {took:?}"));
    }
    Ok(())
}

/// What is wrong with the terminal host of a served daemon stopped with `terminals=true` through
/// `path`.
fn drained_host(name: &str, path: &str, restart: bool) -> Vec<String> {
    let Some(_url) = test_hub() else { return NONE };
    let node = node_dir().map(|dir| dir.display().to_string());
    let spec = case(name, listener(), &["sessions"], json!({"path": node}));
    let mut drain = start(&spec).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
    } else if let Err(failure) = drain_host(&mut drain, path, restart, &mut failures) {
        failures.push(failure);
    }
    failures.extend(drain.teardown());
    failures
}

fn drain_host(
    drain: &mut Drain,
    path: &str,
    restart: bool,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let host = drain
        .daemon
        .terminal_host_pid()
        .ok_or("a served daemon has a terminal host")?;
    post(drain, path)?;
    if restart {
        if !wait_until(OPEN_WAIT, || drain.boots() == 2) {
            return Err(format!("the restart replaces the worker{}", drain.notes()));
        }
        drain.wait_served()?;
    } else {
        drain.wait_daemon_exit()?;
    }
    if pid_alive(host) {
        failures.push(format!("{path} drains the terminal host {host}"));
    }
    Ok(())
}

#[test]
fn restart_with_terminals_drains_the_terminal_host() {
    let path = "/api/admin/restart?terminals=true";
    assert_eq!(drained_host("stop-terminals-restart", path, true), NONE);
}

#[test]
fn shutdown_with_terminals_drains_the_terminal_host() {
    let path = "/api/admin/shutdown?terminals=true";
    assert_eq!(drained_host("stop-terminals-shutdown", path, false), NONE);
}
