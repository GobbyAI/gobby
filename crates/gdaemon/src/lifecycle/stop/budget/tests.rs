use super::*;
use std::path::Path;
use std::process::Command;

fn at(t0: Instant, millis: u64) -> Instant {
    t0 + Duration::from_millis(millis)
}

#[test]
fn drain_timeout_is_twenty_seven_seconds() {
    assert_eq!(
        OVERALL + 2 * HTTP_CANCEL + CHILD_REAP_TAIL + FINALIZER_SETTLE + EXECUTOR_JOINS,
        DRAIN_TIMEOUT,
        "the drain timeout is Python's worst case, summed as it stacks"
    );
    assert_eq!(DRAIN_TIMEOUT, Duration::from_secs(27));
}

#[test]
fn worker_wait_is_twenty_eight_seconds() {
    assert_eq!(ENTRY_SLACK + DRAIN_TIMEOUT, WORKER_WAIT);
    assert_eq!(WORKER_WAIT, Duration::from_secs(28));
}

#[test]
fn worker_deadline_runs_from_sigterm() {
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    let sigterm_at = at(t0, 200);
    assert_eq!(
        budget.worker_deadline(sigterm_at),
        sigterm_at + Duration::from_secs(28),
        "the worker wait starts at SIGTERM"
    );
}

#[test]
fn late_sigterm_caps_worker_deadline_at_t0_plus_28_5() {
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    assert_eq!(
        budget.worker_deadline(at(t0, 3_000)),
        at(t0, 28_500),
        "a SIGTERM after its cap still ends the worker wait by t0 + 28.5 s"
    );
}

#[test]
fn drain_from_sigterm_waits_twenty_eight_seconds() {
    let sigterm_at = Instant::now();
    assert_eq!(
        from_sigterm(sigterm_at),
        sigterm_at + Duration::from_secs(28),
        "a drain outside a stop waits the same 28 s from SIGTERM"
    );
}

#[test]
fn marker_io_bound_is_four_tenths_of_a_second() {
    assert_eq!(MARKER_IO, Duration::from_millis(400));
    let t0 = Instant::now();
    assert_eq!(
        StopBudget::starting(t0).marker_deadline(at(t0, 100)),
        at(t0, 400),
        "a driver that starts in time writes the marker by t0 + 0.4 s"
    );
}

#[test]
fn signal_dispatch_bound_is_a_tenth_of_a_second() {
    assert_eq!(SIGNAL_DISPATCH, Duration::from_millis(100));
    let t0 = Instant::now();
    assert_eq!(
        StopBudget::starting(t0).sigterm_cap,
        at(t0, 500),
        "SIGTERM goes out by t0 + 0.5 s"
    );
}

#[test]
fn marker_deadline_runs_from_a_late_driver_start() {
    let t0 = Instant::now();
    assert_eq!(
        StopBudget::starting(t0).marker_deadline(at(t0, 2_000)),
        at(t0, 2_400),
        "a driver that starts late still gets the whole marker allowance"
    );
}

#[test]
fn reap_ends_half_a_second_after_worker_deadline() {
    assert_eq!(KILL_REAP, Duration::from_millis(500));
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    let sigterm_at = at(t0, 300);
    assert_eq!(
        budget.reap_end(sigterm_at),
        budget.worker_deadline(sigterm_at) + Duration::from_millis(500)
    );
    assert_eq!(budget.reap_end(sigterm_at), at(t0, 28_800));
}

#[test]
fn teardown_ends_half_a_second_inside_escalation() {
    assert_eq!(TEARDOWN_END, ESCALATION - RUST_MARGIN);
    assert_eq!(
        MARKER_IO + SIGNAL_DISPATCH + ENTRY_SLACK + DRAIN_TIMEOUT + KILL_REAP + TEARDOWN,
        TEARDOWN_END,
        "the stop's allocations sum to its end"
    );
    assert_eq!(TEARDOWN_END, Duration::from_millis(31_500));
    let t0 = Instant::now();
    assert_eq!(StopBudget::starting(t0).teardown, at(t0, 31_500));
}

#[test]
fn teardown_allocations_fit() {
    assert_eq!(T1_JOBS + T2_LEASE + T3_GUARD + T4_SERVICES, TEARDOWN);
    assert_eq!(TEARDOWN, Duration::from_millis(2_500));
}

/// Prints the Python constants the budget follows, as one JSON object.
const PYTHON_CONSTANTS: &str = r#"
import json
from gobby import runner_lifecycle_shutdown as lifecycle
from gobby import runner_shutdown_storage as storage
from gobby import shutdown_budget as budget
from gobby.sessions import daemon_notices as notices
print(json.dumps({
    "overall": lifecycle._OVERALL_SHUTDOWN_DEADLINE_SECONDS,
    "http_cancel": lifecycle._HTTP_REQUEST_TASK_CANCEL_TIMEOUT_SECONDS,
    "child_reap_tail": budget.DEADLINE_CHILD_REAP_BUDGET_SECONDS,
    "finalizer_settle": lifecycle._FINALIZER_SETTLE_SECONDS,
    "executor_joins": storage._COVERAGE_EXECUTOR_JOIN_SECONDS
        + storage._DATABASE_EXECUTOR_JOIN_SECONDS
        + storage._WORKTREE_DELETE_JOIN_SECONDS,
    "escalation": budget.DAEMON_STOP_ESCALATION_SECONDS,
    "margin": budget.SHUTDOWN_MARGIN_SECONDS,
    "notice": notices.NOTICE_TIMEOUT_SECONDS,
}))
"#;

/// Reads the Python constants through the synced repository venv's interpreter, which imports
/// gobby on its own.
fn python_constants() -> serde_json::Map<String, serde_json::Value> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(repo.join(".venv/bin/python"))
        .args(["-c", PYTHON_CONSTANTS])
        .current_dir(&repo)
        .output()
        .expect("the repository venv's python runs");
    assert!(
        output.status.success(),
        "reading the Python constants failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("the Python constants are one JSON object")
}

fn seconds(constants: &serde_json::Map<String, serde_json::Value>, name: &str) -> Duration {
    let value = constants
        .get(name)
        .and_then(serde_json::Value::as_f64)
        .unwrap_or_else(|| panic!("the Python constant {name} is a number"));
    Duration::from_secs_f64(value)
}

#[test]
fn budget_fits_python_constants_imported_at_test_time() {
    let python = python_constants();
    for (name, rust) in [
        ("overall", OVERALL),
        ("http_cancel", HTTP_CANCEL),
        ("child_reap_tail", CHILD_REAP_TAIL),
        ("finalizer_settle", FINALIZER_SETTLE),
        ("executor_joins", EXECUTOR_JOINS),
        ("escalation", ESCALATION),
        ("notice", NOTICE),
    ] {
        assert_eq!(rust, seconds(&python, name), "{name} follows Python");
    }
    assert!(
        DRAIN_TIMEOUT <= seconds(&python, "escalation") - seconds(&python, "margin"),
        "Python's own worst case fits inside its escalation with its margin"
    );
    assert_eq!(
        TEARDOWN_END + RUST_MARGIN,
        seconds(&python, "escalation"),
        "the Rust-mode stop ends its margin inside Python's escalation"
    );
}
