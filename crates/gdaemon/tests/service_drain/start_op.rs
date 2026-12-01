//! A stop while a start op after bind is in flight: the stop abandons the op once its frame wait
//! ends, Python's shutdown runs, and gdaemon sends no later start op.

use serde_json::json;

use super::{Leg, assert_clean, case, frames_while_stopping, start, start_ops, test_hub};

/// The parked start op, as the frame log names it.
const PARKED_OP: &str = "services.start.web_chat_runtime";

#[test]
fn sigterm_during_a_start_op_ends_it_and_no_later_start_op_is_sent() {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        "drain-start-op",
        json!([]),
        &[],
        json!({"park": {"step": "start_op", "mode": "yield", "release": false}}),
    );
    let mut drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_parked("a start op") {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    if let Err(failure) = drain.stop_daemon() {
        failures.push(failure);
    }
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the stop ran Python's shutdown and the worker exited cleanly: {events:?}"
        ));
    }
    let frames = drain.frames();
    let ops = start_ops(&frames, worker);
    if ops.last().map(String::as_str) != Some(PARKED_OP) {
        failures.push(format!(
            "no start op is sent after the one in flight, {PARKED_OP}: {ops:?}"
        ));
    }
    let stopping: Vec<_> = frames_while_stopping(&frames)
        .into_iter()
        .cloned()
        .collect();
    if !stopping.is_empty() {
        failures.push(format!(
            "gdaemon sends the stopping worker no frame: {stopping:?}"
        ));
    }
    if drain.boots() != 1 {
        failures.push(format!(
            "the stop replaces no worker: {} boots",
            drain.boots()
        ));
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}
