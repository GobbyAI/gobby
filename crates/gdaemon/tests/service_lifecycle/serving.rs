//! Serving: a Rust-leg worker serves Python's routes once its generation opens, the window in
//! which a write is refused is measured, and a barrier that keeps failing is reported while the
//! operator CLI still works.

use std::time::Instant;

use serde_json::{Value, json};

use super::{
    BOOTS, CLI_LOG, Case, MONITOR_PASSES, READY, WAIT, admission, admission_state, boots, gated,
    get, gobby_cli, held, home_of, json_lines, op_records, output_text, probe_write, read_json,
    release, start, test_hub, wait_open, wait_until,
};

/// The evidence file the window measurement writes under the test's home.
const WINDOW_EVIDENCE: &str = "service-503-window.json";
const DEGRADED_PROBE: &str = "service-lifecycle-probe";
const BARRIER_MARK: &str = "hook_replay_barrier";
const CLASSIFICATION: &str = "hook_barrier_classification";
/// The barrier drain, held in the replacement so the retained alarm can be observed.
const HELD_STEP: &str = "hook_inbox_drain";
const MONITORS: [&str; 2] = [
    "InteractiveAttentionMonitor._check_attention",
    "SessionLivenessMonitor._check_sessions",
];

fn raise_at_classification(once: bool) -> Value {
    json!({"step": CLASSIFICATION, "action": "raise", "once": once})
}

fn degraded(daemon: &gobby_test_support::full_daemon::FullDaemon) -> Option<Vec<String>> {
    let (_, body) = get(daemon, "/api/health")?;
    let names = body["gdaemon"]["degraded"].as_array()?;
    Some(
        names
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
    )
}

/// On a healthy start, the seconds from the first `unbound` admission to `open`, and the seconds
/// during which a write got the gate's 503, are measured, written to the evidence file and
/// printed.
#[test]
fn a_healthy_start_measures_the_write_refusal_window() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    let began = Instant::now();
    let mut first_unbound = None;
    let mut opened = None;
    let mut first_refused = None;
    let mut last_refused = None;
    let mut forwarded_after_open = None;
    let finished = wait_until(WAIT, || {
        let state = admission_state(&daemon);
        let now = began.elapsed();
        if state.as_deref() == Some("unbound") && first_unbound.is_none() {
            first_unbound = Some(now);
        }
        if state.as_deref() == Some("open") && opened.is_none() {
            opened = Some(now);
        }
        let write = probe_write(&daemon);
        if gated(&write) {
            first_refused.get_or_insert(now);
            last_refused = Some(began.elapsed());
        } else if opened.is_some() {
            forwarded_after_open = write.map(|(status, _)| status);
        }
        forwarded_after_open.is_some()
    });
    assert!(
        finished,
        "the generation opened and a write was forwarded after it"
    );
    let opened = opened.expect("the open instant was taken");
    let unbound_to_open = opened.saturating_sub(first_unbound.unwrap_or_default());
    let refused_for = match (first_refused, last_refused) {
        (Some(first), Some(last)) => last.saturating_sub(first),
        _ => Default::default(),
    };
    let evidence = json!({
        "unbound_to_open_seconds": unbound_to_open.as_secs_f64(),
        "write_refused_seconds": refused_for.as_secs_f64(),
        "unbound_observed": first_unbound.is_some(),
        "forwarded_status_after_open": forwarded_after_open,
    });
    std::fs::write(home.join(WINDOW_EVIDENCE), evidence.to_string())
        .expect("write the window evidence");
    println!("service lifecycle 503 window: {evidence}");
    assert!(
        first_refused.is_some(),
        "a write got the gate's 503 before the generation opened: {evidence}"
    );
    assert_ne!(
        forwarded_after_open,
        Some(503),
        "the write is forwarded once the generation is open: {evidence}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Once the generation opens the worker serves Python's routes: `/api/admin/status` names the
/// service the worker marked degraded, startup readiness is set, both lifespan monitors run a
/// pass, and the recovery order ran under the gate with no failed step.
#[test]
fn an_open_generation_serves_python_routes_and_runs_the_order_under_the_gate() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"degraded_mark": DEGRADED_PROBE}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let (status, body) = get(&daemon, "/api/admin/status").expect("the status route answers");
    assert_eq!(status, 200, "the worker serves /api/admin/status: {body}");
    let marked = body["degraded_services"]
        .as_array()
        .is_some_and(|names| names.contains(&json!(DEGRADED_PROBE)));
    assert!(
        marked,
        "the service the worker marked degraded is in degraded_services: {body}"
    );
    let ready = op_records(&home, "start_startup_ready");
    assert!(
        ready
            .iter()
            .any(|record| record["startup_ready"] == json!(true)),
        "the startup-ready op set startup_ready: {ready:?}"
    );
    let passed = wait_until(WAIT, || {
        let passes = json_lines(&home, MONITOR_PASSES);
        MONITORS
            .iter()
            .all(|monitor| passes.iter().any(|pass| pass["monitor"] == json!(monitor)))
    });
    assert!(
        passed,
        "both lifespan monitors ran a pass: {:?}",
        json_lines(&home, MONITOR_PASSES)
    );
    let order_ended = wait_until(WAIT, || home.join(READY).exists());
    assert!(order_ended, "the recovery order reached its readiness op");
    let ready = read_json(&home.join(READY));
    assert_eq!(
        ready["failed_steps"],
        json!([]),
        "no recovery step failed under the gate: {ready}"
    );
    assert_eq!(boots(&home), 1, "the worker was not replaced");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A generation whose barrier classification fails leaves the degraded barrier mark, the failing
/// slot and the incomplete count in place while its replacement's barrier is held at the drain;
/// the complete replacement that opens clears the mark.
#[test]
fn the_barrier_degraded_mark_names_only_the_incomplete_generation() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"hold": {"step": HELD_STEP, "boots": [2]}}),
        park: raise_at_classification(true),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let was_held = wait_until(WAIT, || held(&home, 2, HELD_STEP).exists());
    let during = degraded(&daemon);
    let retained = admission(&daemon);
    release(&home, 2, HELD_STEP);
    assert!(
        was_held,
        "the replacement of the incomplete generation reached its held drain; {BOOTS} holds {} \
         boot(s)",
        boots(&home)
    );
    assert!(
        during
            .as_ref()
            .is_some_and(|names| names.iter().any(|name| name == BARRIER_MARK)),
        "/api/health keeps the barrier mark until a complete barrier: {during:?}"
    );
    let retained = retained.unwrap_or(Value::Null);
    assert_eq!(
        (
            &retained["state"],
            &retained["failing_slot"],
            &retained["incomplete_generations"]
        ),
        (&json!("pending"), &json!(CLASSIFICATION), &json!(1)),
        "the replacement's pending admission keeps the failing slot and the count: {retained}"
    );
    assert!(wait_open(&daemon), "the complete replacement opened");
    let after = degraded(&daemon);
    assert!(
        after
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| name == BARRIER_MARK)),
        "/api/health no longer names the barrier mark after the replacement opened: {after:?}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Waits for two consecutive incomplete generations and returns the admission block then.
fn two_incomplete_generations(daemon: &gobby_test_support::full_daemon::FullDaemon) -> Value {
    let home = home_of(daemon);
    let mut block = Value::Null;
    let reached = wait_until(WAIT, || {
        block = admission(daemon).unwrap_or(Value::Null);
        boots(&home) >= 2 && block["incomplete_generations"].as_u64().unwrap_or(0) >= 2
    });
    assert!(
        reached,
        "two consecutive generations ended incomplete: {block}; {BOOTS} holds {} boot(s)",
        boots(&home)
    );
    block
}

/// A barrier that fails in every generation is loud: `/api/health` and a gated write's 503 name
/// the failing slot and the count, `gobby status` prints them, and `gobby stop` falls back to the
/// signal path once the shutdown request gets the gate's 503.
#[test]
fn a_repeating_sealed_barrier_is_reported_and_gobby_stop_takes_the_signal_path() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        park: raise_at_classification(false),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let block = two_incomplete_generations(&daemon);
    assert_eq!(
        block["failing_slot"],
        json!(CLASSIFICATION),
        "/api/health names the failing slot: {block}"
    );
    let write = probe_write(&daemon);
    assert!(gated(&write), "a write gets the gate's 503: {write:?}");
    let (_, body) = write.unwrap_or_default();
    let refused = &body["backend"]["admission"];
    assert_eq!(
        refused["failing_slot"],
        json!(CLASSIFICATION),
        "the gated 503 names the failing slot: {body}"
    );
    assert!(
        refused["incomplete_generations"].as_u64().unwrap_or(0) >= 2,
        "the gated 503 carries the count: {body}"
    );
    let status = gobby_cli(&daemon, &["status"]);
    let text = output_text(&status);
    assert!(status.status.success(), "gobby status completes: {text}");
    assert!(
        text.contains("Worker admission")
            && text.contains(&format!("failing slot {CLASSIFICATION}")),
        "gobby status prints the admission block: {text}"
    );
    let pid_file = std::fs::read_to_string(home.join("gobby.pid")).unwrap_or_default();
    assert_eq!(
        pid_file.trim().parse::<u32>().ok(),
        Some(daemon.daemon_pid()),
        "the home's pid file names this run's gdaemon before any stop"
    );
    let stop = gobby_cli(&daemon, &["stop"]);
    let text = output_text(&stop);
    assert!(stop.status.success(), "gobby stop completes: {text}");
    let calls = json_lines(&home, CLI_LOG);
    let shutdown = calls
        .iter()
        .find(|call| call["path"] == json!("/api/admin/shutdown"));
    assert_eq!(
        shutdown.map(|call| call["status"].clone()),
        Some(json!(503)),
        "the shutdown request got the gate's 503: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call["kind"] == json!("signal_stop")),
        "the CLI took the signal path: {calls:?}"
    );
    // gdaemon is the harness's unreaped child, so its pid outlives it; the closed front door is
    // the observable stop.
    assert!(
        get(&daemon, "/api/health").is_none(),
        "the daemon is stopped: its front door no longer answers"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// With every write refused by a barrier that keeps failing, `gobby restart` completes: its
/// restart request gets the gate's 503, it stops the daemon on the signal path and starts it
/// again.
#[test]
fn a_repeating_sealed_barrier_lets_gobby_restart_complete() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        park: raise_at_classification(false),
        ..Case::default()
    });
    let home = home_of(&daemon);
    two_incomplete_generations(&daemon);
    let pid_file = std::fs::read_to_string(home.join("gobby.pid")).unwrap_or_default();
    assert_eq!(
        pid_file.trim().parse::<u32>().ok(),
        Some(daemon.daemon_pid()),
        "the home's pid file names this run's gdaemon before the restart"
    );
    let restart = gobby_cli(&daemon, &["restart"]);
    let text = output_text(&restart);
    let calls = json_lines(&home, CLI_LOG);
    // A daemon the restart started is the CLI's, not the harness's: stop it before teardown.
    if get(&daemon, "/api/health").is_some() {
        let restarted = std::fs::read_to_string(home.join("gobby.pid")).unwrap_or_default();
        if restarted.trim().parse::<u32>().ok() != Some(daemon.daemon_pid()) {
            gobby_cli(&daemon, &["stop"]);
        }
    }
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    let requested = calls
        .iter()
        .find(|call| call["path"] == json!("/api/admin/restart"));
    assert_eq!(
        requested.map(|call| call["status"].clone()),
        Some(json!(503)),
        "the restart request got the gate's 503: {calls:?}\n{text}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call["kind"] == json!("signal_stop")),
        "the restart stopped the daemon on the signal path: {calls:?}\n{text}"
    );
    assert!(restart.status.success(), "gobby restart completes: {text}");
}
