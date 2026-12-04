//! `gobby stop` and `gobby restart` against a Rust-mode worker. The CLI takes the admin routes,
//! which Python serves: the stop runs Python's own shutdown sequence in the worker, any frame that
//! reached the stopping worker is answered `worker_unusable` and runs nothing, and a restart
//! reaches a new open generation.

use std::thread;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::pid_alive;
use gobby_test_support::http_sender::post_json;
use serde_json::{Value, json};

use super::{
    Drain, Leg, assert_clean, case, gobby_cli, http_stop_frame_failures, start, test_hub,
    wait_until,
};

/// The two sessions a message goes between, both live.
fn pair() -> Value {
    json!([
        {
            "label": "listener",
            "status": "active",
            "session_type": "terminal",
            "source": "claude",
            "age_minutes": 0,
            "run": null,
        },
        {
            "label": "peer",
            "status": "active",
            "session_type": "terminal",
            "source": "claude",
            "age_minutes": 0,
            "run": null,
        },
    ])
}

/// A Stop hook for the listener session, as a CLI's hook sends it.
fn stop_hook(drain: &Drain) -> (u16, Value) {
    let body = json!({
        "schema_version": 1,
        "hook_type": "stop",
        "source": "claude",
        "critical": false,
        "response_capability": "hook-response.v1",
        "input_data": {
            "session_id": drain.external_ids["listener"],
            "hook_event_name": "Stop",
            "machine_id": drain.machine_id,
            "terminal_context": {"gobby_session_id": drain.session_ids["listener"]},
        },
    });
    let url = format!("{}/api/hooks/execute", drain.daemon.front_door());
    post_json(&url, Some(drain.daemon.operator_key()), &body)
        .unwrap_or_else(|error| (0, json!({"transport": error.to_string()})))
}

/// One message from the listener to the peer through the agents tool route: a write whose
/// dispatch leaves a row.
fn send_message(drain: &Drain) -> (u16, Value) {
    let body = json!({
        "target": "session",
        "target_id": drain.session_ids["peer"],
        "from_session": drain.session_ids["listener"],
        "content": "drain probe",
        "wake": false,
    });
    let url = format!(
        "{}/api/mcp/gobby-agents/tools/send_message",
        drain.daemon.front_door()
    );
    post_json(&url, Some(drain.daemon.operator_key()), &body)
        .unwrap_or_else(|error| (0, json!({"transport": error.to_string()})))
}

/// The messages of `message_type` the seed snapshot counts for `label`.
fn inbox_count(snapshot: &Value, label: &str, kind: &str) -> Option<u64> {
    snapshot["tables"]["session_inbox"]
        .as_array()?
        .iter()
        .find(|row| row["label"] == json!(label))?[kind]
        .as_u64()
}

/// Runs `gobby <command>` on its own thread; the stop waits for gdaemon's exit, which the parked
/// worker holds back.
fn cli_thread(drain: &Drain, command: &'static str) -> thread::JoinHandle<Result<String, String>> {
    let home = drain.home.clone();
    let bin_dir = drain.bin.dir.clone();
    thread::spawn(move || {
        let output = gobby_cli(&home, &bin_dir, &[command])?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() {
            Ok(text)
        } else {
            Err(format!(
                "gobby {command} exited with {}:\n{text}",
                output.status
            ))
        }
    })
}

fn join(handle: thread::JoinHandle<Result<String, String>>) -> Result<String, String> {
    handle
        .join()
        .unwrap_or_else(|_| Err("the CLI thread panicked".to_owned()))
}

/// `gobby stop` runs Python's shutdown in the worker from the admin route: gdaemon sends no
/// signal and no frame, a Stop hook sent during the Stop-hook grace is forwarded and served, and
/// a write sent then is dispatched once. gdaemon exits with the worker and replaces nothing.
#[test]
fn gobby_stop_serves_the_stop_hook_grace_and_sends_the_stopping_worker_no_frame() {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        "drain-stop-grace",
        pair(),
        &["sessions", "session_inbox"],
        json!({"park": {"step": "stop_hook_grace", "mode": "yield", "release": true}}),
    );
    let mut drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    // When each stop phase was reached, from the CLI's start; reported with the CLI's own text
    // when anything fails, since the CLI names why it left the admin route for a signal.
    let began = Instant::now();
    let mut phases: Vec<(&str, Duration)> = Vec::new();
    let stop = cli_thread(&drain, "stop");
    if let Err(failure) = drain.wait_parked("the Stop-hook grace") {
        failures.push(failure);
    } else {
        phases.push(("parked in the grace", began.elapsed()));
        let admission = drain.admission();
        if admission.as_deref() != Some("open") {
            failures.push(format!(
                "admission stays open through the Stop-hook grace: {admission:?}"
            ));
        }
        let (status, body) = stop_hook(&drain);
        phases.push(("stop hook answered", began.elapsed()));
        if status != 200 {
            failures.push(format!(
                "a Stop hook in the grace is forwarded and served: {status} {body}"
            ));
        }
        let listener = drain.session_ids["listener"].clone();
        let dispatched = drain.stop_hooks();
        if dispatched != [listener.clone()] {
            failures.push(format!(
                "the worker's hook manager dispatched the Stop hook for {listener} once: \
                 {dispatched:?}; the hook route answered {status} {body}"
            ));
        }
        let (status, body) = send_message(&drain);
        phases.push(("write answered", began.elapsed()));
        if status != 200 {
            failures.push(format!(
                "a write in the grace is forwarded and served: {status} {body}"
            ));
        }
        if let Err(failure) = drain.release() {
            failures.push(failure);
        }
        phases.push(("released", began.elapsed()));
    }
    // Admission is read until gdaemon exits; once the worker has exited, the exit's reset leaves
    // it unbound.
    let sampled = drain.sample_until_exit(worker);
    phases.push(("gdaemon exited", began.elapsed()));
    match sampled {
        Ok(samples) => {
            let after: Vec<_> = samples
                .iter()
                .filter(|sample| !sample.worker_alive && sample.state.is_some())
                .filter(|sample| sample.state.as_deref() != Some("unbound"))
                .collect();
            if !after.is_empty() {
                failures.push(format!(
                    "the worker's exit resets admission to unbound: {after:?}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    let cli = join(stop).unwrap_or_else(|failure| {
        failures.push("`gobby stop` failed; its text is below".to_owned());
        failure
    });
    phases.push(("gobby stop returned", began.elapsed()));
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the route stopped the worker: gdaemon's SIGTERM (W2, worker_terminated), one \
             shutdown, a clean exit: {events:?}"
        ));
    }
    failures.extend(http_stop_frame_failures(&drain.frames()));
    if drain.boots() != 1 {
        failures.push(format!(
            "the stop replaces no worker: {} boots",
            drain.boots()
        ));
    }
    match drain.snapshot(Leg::Rust) {
        Ok(snapshot) => {
            for (label, kind, wanted) in [
                ("peer", "message", 1),
                ("listener", "daemon_hold", 0),
                ("peer", "daemon_hold", 0),
            ] {
                let observed = inbox_count(&snapshot, label, kind);
                if observed != Some(wanted) {
                    failures.push(format!(
                        "{label} holds {wanted} {kind} row(s): {observed:?} in {snapshot}"
                    ));
                }
            }
        }
        Err(failure) => failures.push(failure),
    }
    let home = drain.home.clone();
    failures.extend(drain.teardown());
    if !failures.is_empty() {
        failures.push(format!(
            "stop phases after `gobby stop` began: {phases:?}; home {}; `gobby stop` said:\n{cli}",
            home.display()
        ));
    }
    assert_clean(&failures);
}

/// After Python's admission close a request reaches the worker and is refused there, and the
/// write it carried leaves no row.
#[test]
fn gobby_stop_dispatches_nothing_after_the_admission_close() {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        "drain-stop-admission-closed",
        pair(),
        &["sessions", "session_inbox"],
        json!({"park": {"step": "admission_closed", "mode": "yield", "release": true}}),
    );
    let mut drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let stop = cli_thread(&drain, "stop");
    if let Err(failure) = drain.wait_parked("the admission close") {
        failures.push(failure);
    } else {
        for (name, (status, body)) in [
            ("a Stop hook", stop_hook(&drain)),
            ("a write", send_message(&drain)),
        ] {
            if status != 503 || body["code"] != json!("shutdown_in_progress") {
                failures.push(format!(
                    "{name} after the admission close gets the worker's shutdown refusal: \
                     {status} {body}"
                ));
            }
        }
        if let Err(failure) = drain.release() {
            failures.push(failure);
        }
    }
    if let Err(failure) = drain.wait_daemon_exit() {
        failures.push(failure);
    }
    if let Err(failure) = join(stop) {
        failures.push(failure);
    }
    match drain.snapshot(Leg::Rust) {
        Ok(snapshot) => {
            let observed = inbox_count(&snapshot, "peer", "message");
            if observed != Some(0) {
                failures.push(format!(
                    "a write after the admission close leaves no row: {observed:?} in {snapshot}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}

/// `gobby restart` retires the worker through Python's shutdown with the restart intent, which
/// sends the hold notice once; gdaemon replaces the worker and the new generation opens.
#[test]
fn gobby_restart_sends_the_hold_notice_and_reaches_a_new_open() {
    let Some(_url) = test_hub() else { return };
    // The worker's restart proof runs the sandbox preflight, which needs the host's Node.js.
    let node = super::node_dir().map(|dir| dir.display().to_string());
    let drain = case(
        "drain-restart",
        pair(),
        &["sessions", "session_inbox"],
        json!({"path": node}),
    );
    let drain = start(&drain, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    let generation = drain.generation();
    let restart = cli_thread(&drain, "restart");
    // Admission is read from the restart until the new generation opens: the retired worker's
    // exit resets it, so a read after that exit and before the new open finds it unbound.
    let mut reset_seen = false;
    let replaced = wait_until(super::OPEN_WAIT, || {
        let state = drain.admission();
        if !pid_alive(worker) && state.as_deref() == Some("unbound") {
            reset_seen = true;
        }
        drain.boots() == 2 && state.as_deref() == Some("open")
    });
    if !replaced {
        failures.push(format!(
            "the restart replaced the worker once and the new one opened: {} boots, admission \
             {:?}",
            drain.boots(),
            drain.admission()
        ));
    }
    if !reset_seen {
        failures.push(
            "admission was read unbound after the retired worker exited and before the new \
             generation opened"
                .to_owned(),
        );
    }
    if let Err(failure) = join(restart) {
        failures.push(failure);
    }
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
    }
    let reopened = drain.generation();
    match (generation, reopened) {
        (Some(before), Some(after)) if after > before => {}
        _ => failures.push(format!(
            "the new worker opened a later generation: {generation:?} then {reopened:?}"
        )),
    }
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the route retired the worker: gdaemon's SIGTERM (W2, worker_terminated), one \
             shutdown, a clean exit: {events:?}"
        ));
    }
    let retired: Vec<Value> = drain
        .frames()
        .into_iter()
        .filter(|frame| frame["pid"] == json!(worker))
        .collect();
    failures.extend(http_stop_frame_failures(&retired));
    match drain.snapshot(Leg::Rust) {
        Ok(snapshot) => {
            for label in ["listener", "peer"] {
                let observed = inbox_count(&snapshot, label, "daemon_hold");
                if observed != Some(1) {
                    failures.push(format!(
                        "{label} holds one hold notice: {observed:?} in {snapshot}"
                    ));
                }
            }
        }
        Err(failure) => failures.push(failure),
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}
