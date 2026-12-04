//! Signal the isolated serve process itself and record the resulting stop.

use std::os::unix::process::ExitStatusExt as _;

use super::*;

struct SignalExit {
    status: ExitStatus,
    log: String,
    worker_events: Vec<String>,
    marker_exists: bool,
}

fn exit_on_sighup(leg: Leg, name: &str) -> SignalExit {
    let case = case(name, json!([]), &[], json!({}));
    let mut drain = start(&case, leg).expect("start the isolated daemon");
    drain
        .wait_served(leg)
        .expect("serve is ready before SIGHUP");
    let worker = drain
        .daemon
        .current_worker_pid()
        .expect("an isolated worker");
    let pid = i32::try_from(drain.daemon.daemon_pid()).expect("a representable PID");
    // SAFETY: The harness still owns this unreaped child PID. Signal only its leader.
    let sent = unsafe { libc::kill(pid, libc::SIGHUP) };
    assert_eq!(sent, 0, "send SIGHUP to the isolated daemon");
    let status = drain
        .wait_daemon_exit()
        .expect("the daemon exits on SIGHUP");
    let result = SignalExit {
        status,
        log: std::fs::read_to_string(drain.home.join(DAEMON_LOG)).expect("read the daemon log"),
        worker_events: drain.events_of(worker),
        marker_exists: drain.home.join("shutdown_intent_active.json").exists()
            || drain.home.join("shutdown_source.json").exists(),
    };
    assert_clean(&drain.teardown());
    result
}

#[test]
fn rust_mode_sighup_takes_the_ordered_stop() {
    let Some(_url) = test_hub() else { return };
    let exit = exit_on_sighup(Leg::Rust, "rust-sighup");
    assert!(
        exit.status.success(),
        "Rust serve handled SIGHUP: {}",
        exit.status
    );
    let phases: Vec<_> = exit
        .log
        .lines()
        .filter_map(|line| line.split_once("stop phase "))
        .filter_map(|(_, rest)| rest.split_whitespace().next())
        .collect();
    assert_eq!(
        phases,
        [
            "admission_closed",
            "marker_written",
            "worker_terminated",
            "worker_reaped",
            "handoff_released",
            "marker_read",
            "jobs_ended",
            "lease_released",
            "handoff_released",
            "services_stopped",
            "front_door_closed",
            "exited",
        ]
    );
    assert!(!exit.marker_exists, "a signal stop wrote no marker");
    assert_eq!(exit.worker_events, ["signal", "shutdown", "exit"]);
}

#[test]
fn python_mode_does_not_register_sighup() {
    let Some(_url) = test_hub() else { return };
    let exit = exit_on_sighup(Leg::Python, "python-sighup");
    assert_eq!(exit.status.signal(), Some(libc::SIGHUP));
}
