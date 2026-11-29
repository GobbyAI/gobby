//! A stop before the worker is serving. Before READY no handler is armed, so the drain's SIGTERM
//! takes Python's default action and nothing unwinds. During the second start entry the handler
//! is armed and the listener is not yet bound: Python's pre-bind shutdown runs and the worker
//! exits cleanly. Either way admission never leaves unbound, the drain replaces nothing, and a
//! fresh start opens.

use serde_json::json;

use super::{Drain, Leg, assert_clean, case, start, test_hub};

/// Whether `gdaemon.admission` reports the unbound state. A missing state is not unbound.
fn unbound(state: Option<&str>) -> bool {
    state == Some("unbound")
}

/// Parks the first worker at `point`, stops gdaemon, checks what the worker did, then relaunches
/// unparked and waits for the new generation to open. `events` is what the parked worker records
/// of the stop.
fn stop_parked_then_relaunch(name: &str, point: &str, mode: &str, events: &[&str]) {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        name,
        json!([]),
        &[],
        json!({"park": {"step": point, "mode": mode, "release": false}}),
    );
    let mut drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    run(&mut drain, point, events, &mut failures);
    failures.extend(drain.teardown());
    assert_clean(&failures);
}

fn run(drain: &mut Drain, point: &str, events: &[&str], failures: &mut Vec<String>) {
    if let Err(failure) = drain.wait_parked(point) {
        failures.push(failure);
        return;
    }
    let Some(worker) = drain.daemon.current_worker_pid() else {
        failures.push("the parked worker is gdaemon's child".to_owned());
        return;
    };
    let parked_state = drain.admission();
    if !unbound(parked_state.as_deref()) {
        failures.push(format!(
            "admission is unbound while the worker is parked at {point}: {parked_state:?}"
        ));
    }
    if let Err(error) = drain.daemon.request_stop() {
        failures.push(format!("request_stop: {error}"));
        return;
    }
    // Admission is read through the drain, while the worker runs and after it has exited, until
    // gdaemon exits: every answered read is unbound. Before READY the SIGTERM's default action
    // ends the worker at once and gdaemon exits right after, so how many reads are answered in
    // that window varies; the parked read above is the one taken with the worker certainly alive.
    let samples = match drain.sample_until_exit(worker) {
        Ok(samples) => samples,
        Err(failure) => {
            failures.push(failure);
            return;
        }
    };
    let left: Vec<_> = samples
        .iter()
        .filter(|sample| !unbound(sample.state.as_deref()))
        .collect();
    if !left.is_empty() {
        failures.push(format!(
            "admission stays unbound through the drain: {left:?}"
        ));
    }
    // gdaemon's drain logs how the worker exited: killed by the SIGTERM's default action before
    // READY, or a clean exit from the pre-bind shutdown. SIGKILL never reaches the leader.
    let status = if events.is_empty() {
        [("signal", "Some(15)"), ("code", "None")]
    } else {
        [("code", "Some(0)"), ("signal", "None")]
    };
    failures.extend(
        drain.drained_failures(worker, &[status[0], status[1], ("leader_killed", "false")]),
    );
    let recorded = drain.events_of(worker);
    if recorded != events {
        failures.push(format!(
            "the worker parked at {point} recorded {events:?} of the stop: {recorded:?}"
        ));
    }
    if drain.boots() != 1 {
        failures.push(format!(
            "the drain replaces no worker: {} boots",
            drain.boots()
        ));
    }
    let stopping: Vec<_> = super::frames_while_stopping(&drain.frames())
        .into_iter()
        .cloned()
        .collect();
    if !stopping.is_empty() {
        failures.push(format!(
            "gdaemon sends the stopping worker no frame: {stopping:?}"
        ));
    }
    drain.clear_park();
    if let Err(error) = drain.daemon.relaunch() {
        failures.push(format!("relaunch: {error}"));
        return;
    }
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
    }
}

/// A SIGTERM while the handshake frame is in hand kills the worker by the default action.
#[test]
fn sigterm_during_the_handshake_takes_the_default_action_and_a_fresh_start_opens() {
    stop_parked_then_relaunch("drain-pre-ready-handshake", "handshake", "block", &[]);
}

/// A SIGTERM inside an initialize phase of the create window kills the worker by the default
/// action.
#[test]
fn sigterm_during_an_initialize_phase_takes_the_default_action_and_a_fresh_start_opens() {
    stop_parked_then_relaunch(
        "drain-pre-ready-initialize",
        "initialize_phase",
        "block",
        &[],
    );
}

/// A SIGTERM during the second start entry runs Python's pre-bind shutdown, which abandons the
/// parked op after its frame wait, and the worker exits cleanly.
#[test]
fn sigterm_during_the_second_start_entry_runs_the_pre_bind_shutdown_and_exits_cleanly() {
    stop_parked_then_relaunch(
        "drain-pre-bind-entry",
        "owner_loop_bindings",
        "yield",
        &["signal", "shutdown", "exit"],
    );
}
