//! Python mode: the same stop runs no admission event. gdaemon installs no admission watch, so
//! `/api/health` never carries the `gdaemon.admission` block, before the stop or while the worker
//! drains, and the full runner still runs Python's shutdown from its own signal handler.

use std::thread;
use std::time::Duration;

use serde_json::json;

use super::{Leg, assert_clean, case, start, test_hub};

#[test]
fn a_python_mode_stop_runs_no_admission_event() {
    let Some(_url) = test_hub() else { return };
    let drain = case("drain-python-mode", json!([]), &[], json!({}));
    let mut drain = start(&drain, Leg::Python).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Python) {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    let mut blocks = Vec::new();
    match drain.health() {
        Some(health) => blocks.push(health["gdaemon"].clone()),
        None => failures.push("/api/health answers before the stop".to_owned()),
    }
    if let Err(error) = drain.daemon.request_stop() {
        failures.push(format!("request_stop: {error}"));
    }
    // Read the health body while the drain runs, until gdaemon exits.
    let mut exited = false;
    for _ in 0..600 {
        if let Some(health) = drain.health() {
            blocks.push(health["gdaemon"].clone());
        }
        match drain.daemon.wait_exit(Duration::from_millis(100)) {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                failures.push(format!("wait for gdaemon: {error}"));
                break;
            }
        }
    }
    if !exited {
        failures.push(format!("gdaemon exited after the stop{}", drain.notes()));
    }
    // Python closes its HTTP admission when the stop begins, so whether any read in the drain is
    // answered varies; the read before the stop keeps the check from passing with no sample.
    let seen: Vec<_> = blocks.iter().filter(|block| !block.is_null()).collect();
    if !seen.is_empty() {
        failures.push(format!(
            "no gdaemon admission block appears in Python mode: {seen:?}"
        ));
    }
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the full runner ran Python's shutdown from its handler: {events:?}"
        ));
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}
