//! A restart marker written after the stop's SIGTERM, once the worker's signal handler has read
//! no marker, and before Python's hold point re-reads it, still sends the hold notice. The worker
//! parks at the hold point; the marker is written only while it is parked, then the park is
//! released. The control stop writes no marker and sends no hold notice.

use std::path::Path;
use std::process::Command;

use gobby_test_support::full_daemon::checkout_python;
use serde_json::{Value, json};

use super::{Drain, Leg, REPO_ROOT, case, listener, start, test_hub};

/// Writes the active shutdown marker with the restart intent in `home`, as a restart's sender
/// does, through Python's own writer.
const WRITE_MARKER: &str = r#"
import sys
from pathlib import Path

from gobby.shutdown_intent import write_shutdown_intent

write_shutdown_intent("drain-probe", "restart", home=Path(sys.argv[1]))
"#;

pub(super) fn write_restart_marker(home: &Path) -> Result<(), String> {
    let repo = Path::new(REPO_ROOT);
    let output = Command::new(checkout_python(repo))
        .arg("-c")
        .arg(WRITE_MARKER)
        .arg(home)
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", repo.join("src"))
        .output()
        .map_err(|error| format!("write the marker: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "the marker writer exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

fn hold_notices(snapshot: &Value) -> Option<u64> {
    snapshot["tables"]["session_inbox"]
        .as_array()?
        .iter()
        .find(|row| row["label"] == json!("listener"))?["daemon_hold"]
        .as_u64()
}

/// Stops a served Rust-leg daemon with the worker parked at the hold point, writes the restart
/// marker there when `late_marker` is set, releases the park and returns the listener's hold
/// notices.
fn stop_through_the_hold_point(name: &str, late_marker: bool) -> (Option<u64>, Vec<String>) {
    let drain = case(
        name,
        listener(),
        &["sessions", "session_inbox"],
        json!({"park": {"step": "hold_notice", "mode": "block", "release": true}}),
    );
    let mut drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    let holds = parked_stop(&mut drain, late_marker, &mut failures);
    failures.extend(drain.teardown());
    (holds, failures)
}

fn parked_stop(drain: &mut Drain, late_marker: bool, failures: &mut Vec<String>) -> Option<u64> {
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
        return None;
    }
    let Some(worker) = drain.daemon.current_worker_pid() else {
        failures.push("the served worker is gdaemon's child".to_owned());
        return None;
    };
    if let Err(error) = drain.daemon.request_stop() {
        failures.push(format!("request_stop: {error}"));
        return None;
    }
    if let Err(failure) = drain.wait_parked("the hold point") {
        failures.push(failure);
        return None;
    }
    // The handler has run and read no marker; the shutdown has begun and not reached the hold.
    let before = drain.events_of(worker);
    if before != ["signal", "shutdown"] {
        failures.push(format!(
            "the handler ran before the hold point was reached: {before:?}"
        ));
    }
    if late_marker && let Err(failure) = write_restart_marker(&drain.home) {
        failures.push(failure);
    }
    if let Err(failure) = drain.release() {
        failures.push(failure);
    }
    if let Err(failure) = drain.wait_daemon_exit() {
        failures.push(failure);
    }
    match drain.snapshot(Leg::Rust) {
        Ok(snapshot) => hold_notices(&snapshot),
        Err(failure) => {
            failures.push(failure);
            None
        }
    }
}

#[test]
fn a_restart_marker_written_after_the_stop_signal_still_sends_the_hold_notice() {
    let Some(_url) = test_hub() else { return };
    let (holds, mut failures) = stop_through_the_hold_point("drain-late-marker", true);
    if holds != Some(1) {
        failures.push(format!(
            "the listener holds one hold notice after the late marker: {holds:?}"
        ));
    }
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn a_stop_with_no_marker_at_the_hold_point_sends_no_hold_notice() {
    let Some(_url) = test_hub() else { return };
    let (holds, mut failures) = stop_through_the_hold_point("drain-no-marker", false);
    if holds != Some(0) {
        failures.push(format!(
            "the listener holds no hold notice after a plain stop: {holds:?}"
        ));
    }
    assert_eq!(failures, Vec::<String>::new());
}
