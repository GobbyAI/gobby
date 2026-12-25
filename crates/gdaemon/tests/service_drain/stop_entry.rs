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
use super::{
    Drain, EXIT_WAIT, OPEN_WAIT, PARK_WAIT, PARKED, case, listener, node_dir, start, test_hub,
    wait_until,
};

/// What a test's failures equal when it has none.
const NONE: Vec<String> = Vec::new();

const WRITTEN: &str = "stop phase marker_written";
const ENTRY: &str = "worker stop: shutdown entry";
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
const BACK_PARK_ARM: &str = "recovery-arm-back-park.json";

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

#[derive(Debug, Default)]
struct BackParkProgress {
    listener_eligible: Option<bool>,
    arm_published: bool,
    arm_consumed: bool,
    proof_matched: bool,
}

/// Starts a Rust-leg drain and returns any failure to reach the BACK notice park.
fn parked(name: &str, drain: Value) -> (Drain, Vec<String>) {
    let spec = case(name, listener(), &["sessions", "session_inbox"], drain);
    let drain = start(&spec).expect("start");
    let mut progress = BackParkProgress::default();
    let failures = match arm_back_park(&drain, &mut progress) {
        Ok(()) => {
            eprintln!("BACK park verified for {name} on periodic.poll");
            Vec::new()
        }
        Err(phase) => {
            let native_notice_frame = drain.frames().iter().any(|frame| {
                frame["op"] == "submit_notice_wakes" || frame["op"] == "restart_notice"
            });
            let notice_log = logs(&drain.home);
            let notice_warning = [
                "Daemon notice refused",
                "Daemon notice failed",
                "Daemon notice reached its deadline",
            ]
            .iter()
            .any(|message| notice_log.contains(*message));
            vec![format!(
                "BACK park did not reach {phase} within {PARK_WAIT:?}: admission {:?}, \
                 recovery pending {:?}, progress {progress:?}, park present {}, native notice frame {}, \
                 daemon notice warning {}{}",
                drain.admission(),
                drain.row_pending(),
                drain.home.join(PARKED).is_file(),
                native_notice_frame,
                notice_warning,
                drain.notes()
            )]
        }
    };
    (drain, failures)
}

fn arm_back_park(drain: &Drain, progress: &mut BackParkProgress) -> Result<(), &'static str> {
    let deadline = Instant::now() + PARK_WAIT;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    if !wait_until(remaining(), || {
        drain.admission().as_deref() == Some("open")
            && drain.row_pending() == Some(false)
            && !remaining().is_zero()
    }) {
        return Err("open admission and completed recovery");
    }

    let recipient = drain.session_ids["listener"]
        .as_str()
        .ok_or("seeded listener identity")?;
    let machine = drain
        .machine_id
        .as_str()
        .ok_or("fixture machine identity")?;
    let listener_is_local_and_active =
        listener_eligible(&drain.database_url, recipient, machine, deadline)?;
    progress.listener_eligible = Some(listener_is_local_and_active);
    if !listener_is_local_and_active || remaining().is_zero() {
        return Err("active listener on the fixture machine");
    }

    let attempt = uuid::Uuid::new_v4().to_string();
    let arm = drain.home.join(BACK_PARK_ARM);
    let draft = arm.with_extension("tmp");
    std::fs::write(
        &draft,
        json!({"attempt": attempt, "listener": recipient}).to_string(),
    )
    .and_then(|()| std::fs::rename(&draft, &arm))
    .map_err(|_| "arm publication")?;
    progress.arm_published = true;
    let marker = drain.home.join(PARKED);
    let proof = json!({"attempt": attempt, "carrier": "periodic.poll"});
    if !wait_until(remaining(), || {
        progress.arm_consumed = !arm.exists();
        progress.proof_matched = std::fs::read(&marker)
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .as_ref()
            == Some(&proof);
        progress.arm_consumed && progress.proof_matched && !remaining().is_zero()
    }) {
        return Err("consumed arm and matching periodic.poll park proof");
    }
    // The serve loop awaits each frame before reading another, and the recorder appends
    // its answer before returning. The parked poll must still be the last record.
    if !drain.frames().last().is_some_and(|frame| {
        frame["command"] == "invoke" && frame["op"] == "periodic.poll" && frame["stopping"] == false
    }) || remaining().is_zero()
    {
        return Err("live periodic.poll frame at park entry");
    }
    Ok(())
}

fn listener_eligible(
    database_url: &str,
    recipient: &str,
    machine: &str,
    deadline: Instant,
) -> Result<bool, &'static str> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "isolated listener lookup runtime")?;
    runtime.block_on(async {
        tokio::time::timeout_at(deadline.into(), async {
            let (database, connection) =
                tokio_postgres::connect(database_url, tokio_postgres::NoTls)
                    .await
                    .map_err(|_| "isolated listener database connection")?;
            tokio::spawn(connection);
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            if remaining_ms == 0 {
                return Err("isolated listener lookup deadline");
            }
            // Also release a server-side lock wait if the client deadline closes the socket.
            database
                .query_one(
                    "SELECT set_config('statement_timeout', $1, false)",
                    &[&remaining_ms.to_string()],
                )
                .await
                .map_err(|_| "isolated listener statement timeout")?;
            let row = database
                .query_opt(
                    "SELECT status = 'active' AND machine_id::text = $2
                     FROM sessions WHERE id::text = $1",
                    &[&recipient, &machine],
                )
                .await
                .map_err(|_| "isolated listener lookup")?;
            Ok(row.is_some_and(|row| row.get::<_, Option<bool>>(0) == Some(true)))
        })
        .await
        .map_err(|_| "isolated listener lookup deadline")?
    })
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

/// The BACK notice wake op is held when an HTTP stop commits. The op gives its frame up on
/// SIGTERM and shutdown enters within one second. A restart cannot commit here: its start
/// proof waits for the frame the notice holds.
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
        if !drain
            .drain_events()
            .iter()
            .any(|event| event["event"] == "back_wake_aborted")
        {
            failures.push("the BACK notice wake aborts on the shutdown request".into());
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
