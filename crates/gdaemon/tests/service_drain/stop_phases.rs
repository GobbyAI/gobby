//! Kill gdaemon at each stop phase and relaunch it on the same home and run database.
//!
//! An admin restart or shutdown is sent to the Rust leg, and gdaemon's and its worker's groups
//! are killed once the daemon log names the phase. A phase that passes faster than the log is
//! read is killed later, so each case judges the marker by the last phase the log holds. A
//! restart respawns after `marker_read`, so only a shutdown reaches the teardown phases.

use std::time::{Duration, Instant};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::full_daemon::pid_alive;
use gobby_test_support::http_sender::post_json;
use serde_json::{Value, json};

use super::{
    DAEMON_LOG, Drain, Leg, OPEN_WAIT, assert_clean, case, listener, node_dir, start, test_hub,
    wait_until,
};

const ACTIVE_MARKER: &str = "shutdown_intent_active.json";
/// Past a committed stop's whole budget (31.5 s), so a phase that never logs ends the wait.
const PHASE_WAIT: Duration = Duration::from_secs(40);
/// How often the log is read while a phase is awaited.
const PHASE_POLL: Duration = Duration::from_millis(1);
/// A relaunch's BACK follows readiness; a second one would follow it at once.
const BACK_SETTLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Restart,
    Shutdown,
}

impl Action {
    fn path(self) -> &'static str {
        match self {
            Self::Restart => "/api/admin/restart",
            Self::Shutdown => "/api/admin/shutdown",
        }
    }
}

/// The stop phases the daemon log holds, in order.
fn phases(drain: &Drain) -> Vec<String> {
    std::fs::read_to_string(drain.home.join(DAEMON_LOG))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("stop phase "))
        .filter_map(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The BACK notices the listener holds.
fn backs(drain: &Drain) -> Result<u64, String> {
    let snapshot = drain.snapshot(Leg::Rust)?;
    snapshot["tables"]["session_inbox"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["label"] == json!("listener")))
        .and_then(|row| row["daemon_back"].as_u64())
        .ok_or_else(|| format!("the snapshot counts the listener's BACK notices: {snapshot}"))
}

/// How many sessions of this run's database hold the hub lease's name, and whether the handoff
/// shutdown lock is free.
fn hub_state(drain: &Drain) -> Result<(i64, bool), String> {
    let mut client = connect_readwrite_without_grant(&drain.database_url)
        .map_err(|error| format!("connect to the run database: {error:#}"))?;
    let leases: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND application_name LIKE 'gobby-lease-v1:%'",
            &[],
        )
        .map_err(|error| format!("count the lease sessions: {error}"))?
        .get(0);
    let machine = drain
        .machine_id
        .as_str()
        .ok_or("the seed reports the machine id")?;
    let key = format!("gobby:handoff-shutdown:{machine}");
    // Outside a transaction block the lock ends with the statement.
    let free: bool = client
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .map_err(|error| format!("try the handoff lock: {error}"))?
        .get(0);
    Ok((leases, free))
}

/// The active marker's intent, or `None` when there is no marker.
fn marker_intent(drain: &Drain) -> Option<String> {
    let text = std::fs::read_to_string(drain.home.join(ACTIVE_MARKER)).ok()?;
    let record: Value = serde_json::from_str(&text).ok()?;
    record["intent"].as_str().map(str::to_owned)
}

fn kill_at(action: Action, phase: &str) {
    let Some(_url) = test_hub() else { return };
    // A restart's start proof runs the sandbox preflight, which needs the host's Node.js.
    let node = node_dir().map(|dir| dir.display().to_string());
    let spec = case(
        &format!("stop-phase-{action:?}-{phase}").to_lowercase(),
        listener(),
        &["sessions", "session_inbox"],
        json!({"path": node}),
    );
    let mut drain = start(&spec, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
    } else if let Err(failure) = run(&mut drain, action, phase, &mut failures) {
        failures.push(failure);
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}

fn run(
    drain: &mut Drain,
    action: Action,
    phase: &str,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let host = drain.daemon.terminal_host_pid();
    let url = format!("{}{}", drain.daemon.front_door(), action.path());
    let (status, body) = post_json(&url, Some(drain.daemon.operator_key()), &json!({}))
        .map_err(|error| format!("{action:?} answers: {error}"))?;
    if status != 200 {
        return Err(format!("{action:?} is admitted: {status} {body}"));
    }
    let deadline = Instant::now() + PHASE_WAIT;
    let mut exited = false;
    while !exited && Instant::now() < deadline && !phases(drain).iter().any(|seen| seen == phase) {
        exited = drain
            .daemon
            .wait_exit(PHASE_POLL)
            .map_err(|error| format!("wait for gdaemon: {error}"))?
            .is_some();
    }
    let reached = phases(drain);
    if !reached.iter().any(|seen| seen == phase) {
        failures.push(format!("the stop logs phase {phase}: {reached:?}"));
    }
    if !exited {
        drain
            .daemon
            .kill_hard()
            .map_err(|error| format!("kill at {phase}: {error}"))?;
    }
    let landed = phases(drain);
    let read = landed.iter().any(|seen| seen == "marker_read");
    let intent = marker_intent(drain);
    match action {
        Action::Restart if intent.as_deref() != Some("restart") => failures.push(format!(
            "a restart marker survives the kill at {landed:?}: {intent:?}"
        )),
        Action::Shutdown if read && intent.is_some() => failures.push(format!(
            "a consumed stop marker is gone after {landed:?}: {intent:?}"
        )),
        _ => {}
    }
    let before = backs(drain)?;
    let (_, free) = hub_state(drain)?;
    if !free {
        failures.push(format!("the handoff lock is free after {landed:?}"));
    }
    drain
        .daemon
        .relaunch()
        .map_err(|error| format!("relaunch after {landed:?}: {error}"))?;
    drain.wait_served(Leg::Rust)?;
    let (leases, _) = hub_state(drain)?;
    if leases != 1 {
        failures.push(format!("the relaunch holds the lease once: {leases}"));
    }
    if let Some(host) = host
        && (!pid_alive(host) || drain.daemon.terminal_host_pid() != Some(host))
    {
        failures.push(format!(
            "the terminal host {host} is kept without terminals=true: {:?}",
            drain.daemon.terminal_host_pid()
        ));
    }
    if !wait_until(OPEN_WAIT, || backs(drain).is_ok_and(|count| count > before)) {
        failures.push(format!("the healthy relaunch sends BACK: {before} before"));
    }
    std::thread::sleep(BACK_SETTLE);
    let after = backs(drain)?;
    if after != before + 1 {
        failures.push(format!(
            "the relaunch sends BACK exactly once: {before} then {after}"
        ));
    }
    Ok(())
}

macro_rules! kill_cases {
    ($($name:ident: $action:ident at $phase:literal;)*) => {
        $(#[test]
        fn $name() {
            kill_at(Action::$action, $phase);
        })*
    };
}

kill_cases! {
    restart_killed_at_marker_written: Restart at "marker_written";
    restart_killed_at_worker_terminated: Restart at "worker_terminated";
    restart_killed_at_worker_reaped: Restart at "worker_reaped";
    restart_killed_at_handoff_released: Restart at "handoff_released";
    restart_killed_at_marker_read: Restart at "marker_read";
    shutdown_killed_at_marker_written: Shutdown at "marker_written";
    shutdown_killed_at_worker_terminated: Shutdown at "worker_terminated";
    shutdown_killed_at_worker_reaped: Shutdown at "worker_reaped";
    shutdown_killed_at_handoff_released: Shutdown at "handoff_released";
    shutdown_killed_at_marker_read: Shutdown at "marker_read";
    shutdown_killed_at_jobs_ended: Shutdown at "jobs_ended";
    shutdown_killed_at_lease_released: Shutdown at "lease_released";
    shutdown_killed_at_services_stopped: Shutdown at "services_stopped";
    shutdown_killed_at_front_door_closed: Shutdown at "front_door_closed";
}
