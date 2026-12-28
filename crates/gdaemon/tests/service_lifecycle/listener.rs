//! Listener loss and failure: a Rust-leg worker whose bound listener ends is replaced and its
//! replacement serves writes again, a start-list failure before bind replaces the worker without
//! opening its generation, and a stop does not replace the worker.

use std::process::Command;
use std::time::Instant;

use gobby_test_support::full_daemon::{FullDaemon, pid_alive};
use gobby_test_support::http_sender::{SendError, post_json};
use serde_json::{Value, json};

use super::{
    BOOTS, Case, PROBE_WRITE, WAIT, admission, admission_state, boots, gated, home_of, json_lines,
    op_records, probe_write, start, test_hub, wait_open, wait_until,
};

const DROP_LISTENER: &str = "service-drop-listener";
const LISTENER_DROPPED: &str = "service-listener-dropped";
const ENTRY_FAILED: &str = "service-entry-failed";
const PROBE_ATTEMPTS: usize = 4;

/// Retry only a send timeout. Keep the status and PID for assertions without exposing the body.
fn answered_probe(daemon: &FullDaemon) -> (Option<u16>, Option<u64>) {
    let url = format!("{}{PROBE_WRITE}", daemon.front_door());
    let body_read_prefix = format!("{url}: reading the body: ");
    for attempt in 1..=PROBE_ATTEMPTS {
        let started = Instant::now();
        let reply = post_json(&url, Some(daemon.operator_key()), &json!({}));
        let outcome = match &reply {
            Ok(_) => "response",
            Err(SendError::Transport(detail)) if detail.starts_with(&body_read_prefix) => {
                "body-read-error"
            }
            Err(SendError::Transport(detail))
                if detail.contains("timed out") || detail.contains("timeout") =>
            {
                "send-timeout"
            }
            Err(SendError::Transport(_)) => "send-error",
            Err(SendError::Response(_)) => "body-decode-error",
            Err(SendError::Case(_)) => "request-encode-error",
            Err(SendError::MissingCredential(_)) => "missing-credential",
        };
        let (status, pid) = match reply {
            Ok((status, body)) => (Some(status), body["worker_pid"].as_u64()),
            Err(_) => (None, None),
        };
        eprintln!(
            "listener probe attempt {attempt}: {outcome}, status {status:?}, elapsed {:?}",
            started.elapsed()
        );
        if outcome != "send-timeout" {
            return (status, pid);
        }
    }
    (None, None)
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
    let mut daemon = start(Case {
        directives: json!({"drop_listener": true}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the first generation opened");
    let original_pid = first_worker_pid(&home);
    let before = answered_probe(&daemon);
    if before.0 != Some(200) || before.1.is_none() || before.1 != original_pid.as_u64() {
        let retention = if daemon.retain_run_root() {
            format!("retained artifacts {}", daemon.home().display())
        } else {
            "artifact retention unavailable".to_owned()
        };
        let snapshot = admission(&daemon).unwrap_or(Value::Null);
        let state = match snapshot["state"].as_str() {
            Some("open") => "open",
            Some("pending") => "pending",
            Some(_) => "other",
            None => "unavailable",
        };
        let bound = op_records(&home, "start_http_serve").iter().any(|record| {
            record["pid"] == original_pid && record["result"]["result"]["bound"] == true
        });
        eprintln!(
            "listener probe fixture: admission {state}, generation {:?}, boots {}, first listener \
             bound {bound}, first worker live {:?}, daemon live {}, {retention}",
            snapshot["generation"].as_u64(),
            boots(&home),
            original_pid
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .map(pid_alive),
            pid_alive(daemon.daemon_pid())
        );
    }
    assert_eq!(
        before.0,
        Some(200),
        "a write is served while the first generation is open"
    );
    let original_pid = original_pid
        .as_u64()
        .expect("first boot recorded the worker PID");
    assert_eq!(
        before.1,
        Some(original_pid),
        "the original worker served the write"
    );
    std::fs::write(home.join(DROP_LISTENER), "").expect("ask the worker to end its listener");
    assert!(
        wait_until(WAIT, || home.join(LISTENER_DROPPED).exists()),
        "the first worker ended its listener"
    );
    let mut refused_in_gap = None;
    let reopened = wait_until(WAIT, || {
        let write = probe_write(&daemon);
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
    let after = answered_probe(&daemon);
    assert_eq!(
        after.0,
        Some(200),
        "a write is served once the replacement's generation is open"
    );
    let boot_records = json_lines(&home, BOOTS);
    assert_eq!(boot_records.len(), 2, "exactly one replacement was spawned");
    let replacement_pid = boot_records[1]["pid"]
        .as_u64()
        .expect("second boot recorded the worker PID");
    assert_ne!(
        original_pid, replacement_pid,
        "the replacement has a new PID"
    );
    assert_eq!(
        after.1,
        Some(replacement_pid),
        "the replacement served the write"
    );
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
