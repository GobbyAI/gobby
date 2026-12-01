//! Listener loss and failure: a Rust-leg worker whose bound listener ends is replaced and its
//! replacement serves writes again, a start-list failure before bind replaces the worker without
//! opening its generation, and a stop does not replace the worker.

use std::process::Command;

use serde_json::json;

use super::{
    BOOTS, Case, WAIT, admission_state, boots, gated, home_of, json_lines, op_records, post, start,
    test_hub, wait_open, wait_until,
};

const DROP_LISTENER: &str = "service-drop-listener";
const LISTENER_DROPPED: &str = "service-listener-dropped";
const ENTRY_FAILED: &str = "service-entry-failed";
/// A write the worker answers 200 to and that changes no row: the definition reload.
const RELOAD: &str = "/api/admin/workflows/reload";

fn reload(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
) -> Option<(u16, serde_json::Value)> {
    post(daemon, RELOAD, &json!({}))
}

/// Timed-out sends the answered reload may retry on a loaded host.
const RELOAD_TIMEOUT_RETRIES: usize = 3;

/// The first answered reload: a send that times out is retried, up to a few times, and any
/// answer, whatever its status, is returned as it is.
fn answered_reload(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
) -> Option<(u16, serde_json::Value)> {
    (0..=RELOAD_TIMEOUT_RETRIES).find_map(|_| reload(daemon))
}

/// The pid of the first worker the supervisor spawned.
fn first_worker_pid(home: &std::path::Path) -> serde_json::Value {
    json_lines(home, BOOTS)
        .first()
        .map(|boot| boot["pid"].clone())
        .unwrap_or_default()
}

/// A bound listener that ends with no shutdown requested ends its worker; the supervisor spawns
/// a replacement, a write gets the gate's 503 during the gap and 200 once the new generation
/// opens.
#[test]
fn a_lost_listener_replaces_the_worker_and_writes_resume_after_the_new_open() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"drop_listener": true}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the first generation opened");
    let before = answered_reload(&daemon);
    assert_eq!(
        before.as_ref().map(|(status, _)| *status),
        Some(200),
        "a write is served while the first generation is open: {before:?}"
    );
    std::fs::write(home.join(DROP_LISTENER), "").expect("ask the worker to end its listener");
    assert!(
        wait_until(WAIT, || home.join(LISTENER_DROPPED).exists()),
        "the first worker ended its listener"
    );
    let mut refused_in_gap = None;
    let reopened = wait_until(WAIT, || {
        let write = reload(&daemon);
        if gated(&write) && refused_in_gap.is_none() {
            refused_in_gap = write.clone();
        }
        boots(&home) >= 2 && admission_state(&daemon).as_deref() == Some("open")
    });
    assert!(
        reopened,
        "a replacement worker was spawned and its generation opened; {BOOTS} holds {} boot(s)",
        boots(&home)
    );
    assert!(
        refused_in_gap.is_some(),
        "a write got the gate's 503 between the lost listener and the new open"
    );
    let after = answered_reload(&daemon);
    assert_eq!(
        after.as_ref().map(|(status, _)| *status),
        Some(200),
        "a write is served once the replacement's generation is open: {after:?}"
    );
    assert_eq!(boots(&home), 2, "exactly one replacement was spawned");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A failure at `coordination_waits`, before the listener is bound, kills and respawns the
/// worker; its generation never binds, so it never opens, and the replacement opens.
#[test]
fn a_coordination_waits_failure_respawns_the_worker_and_never_opens_its_generation() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"fail_entry": "coordination_waits"}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let reopened = wait_until(WAIT, || {
        boots(&home) >= 2 && admission_state(&daemon).as_deref() == Some("open")
    });
    assert!(
        reopened,
        "the failed worker was replaced and the replacement opened; {BOOTS} holds {} boot(s)",
        boots(&home)
    );
    assert!(
        home.join(ENTRY_FAILED).exists(),
        "the coordination_waits op raised"
    );
    let first = first_worker_pid(&home);
    let failed: Vec<_> = op_records(&home, "start_coordination_waits")
        .into_iter()
        .filter(|record| record["pid"] == first)
        .collect();
    assert!(
        failed.iter().any(|record| record["raised"] == json!(true)),
        "the first worker's coordination_waits op raised: {failed:?}"
    );
    let bound: Vec<_> = op_records(&home, "start_http_serve")
        .into_iter()
        .filter(|record| record["pid"] == first)
        .collect();
    assert!(
        bound.is_empty(),
        "the first worker never bound its listener, so its generation never opened: {bound:?}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A stop of an open generation drains the worker and gdaemon exits with no replacement spawned.
#[test]
fn a_stop_does_not_replace_the_worker() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let signalled = Command::new("/bin/kill")
        .arg("-TERM")
        .arg(daemon.daemon_pid().to_string())
        .status()
        .expect("signal gdaemon");
    assert!(signalled.success(), "gdaemon took the stop signal");
    let stopped = wait_until(WAIT, || super::get(&daemon, "/api/health").is_none());
    assert!(stopped, "gdaemon stopped its front door");
    assert_eq!(
        boots(&home),
        1,
        "the stop spawned no replacement worker: {:?}",
        json_lines(&home, BOOTS)
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
