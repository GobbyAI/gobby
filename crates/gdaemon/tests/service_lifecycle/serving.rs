//! Serving: a Rust-leg worker serves Python's routes once its generation opens, the window in
//! which a write is refused is measured, and a barrier that keeps failing is reported while the
//! operator CLI still works.

use std::time::Instant;

use gobby_core::bootstrap::RouteBackend;
use serde_json::{Value, json};

use super::{
    BOOTS, CLI_LOG, Case, MONITOR_PASSES, READY, WAIT, admission, admission_state,
    assert_spoiled_generations, boots, gated, get, gobby_cli, held, home_of, json_lines,
    op_records, output_text, probe_write, read_json, release, start, test_hub, wait_open,
    wait_until,
};

/// The evidence file the window measurement writes under the test's home.
const WINDOW_EVIDENCE: &str = "service-503-window.json";
const DEGRADED_PROBE: &str = "service-lifecycle-probe";
const BARRIER_MARK: &str = "hook_replay_barrier";
const CLASSIFICATION: &str = "hook_barrier_classification";
const SHUTDOWN: &str = "/api/admin/shutdown";
const RESTART: &str = "/api/admin/restart";
const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";
/// The file that arms the barrier drain hold for every worker started after it is written.
const ARMED: &str = "service-hold-armed";
/// The barrier drain, held in the replacement so the retained alarm can be observed.
const HELD_STEP: &str = "hook_inbox_drain";
const MONITORS: [&str; 2] = [
    "InteractiveAttentionMonitor._check_attention",
    "SessionLivenessMonitor._check_sessions",
];

fn raise_at_classification(once: bool) -> Value {
    json!({"step": CLASSIFICATION, "action": "raise", "once": once})
}

pub(super) fn degraded(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
) -> Option<Vec<String>> {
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
        first_unbound.is_some(),
        "the window starts at an observed unbound admission: {evidence}"
    );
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
        hooks_backend: Some(RouteBackend::Proxy),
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

/// The parts of a plain stop or restart refusal on a gate that never opened: the explanation
/// that a worker an earlier supervisor started cannot be ruled out, and the override flag.
pub(super) fn refused_for_an_earlier_worker(output: &std::process::Output) -> bool {
    let text = output_text(output);
    !output.status.success() && text.contains("earlier supervisor") && text.contains("--force")
}

/// Whether no request to any of `paths` was served, every one the CLI sent getting the gate's
/// 503, and the CLI took the signal path.
fn refused_then_signalled(calls: &[Value], paths: &[&str]) -> bool {
    calls
        .iter()
        .filter(|call| paths.iter().any(|path| call["path"] == json!(path)))
        .all(|call| call["status"] == json!(503) && call["gated"] == json!(true))
        && calls
            .iter()
            .any(|call| call["kind"] == json!("signal_stop"))
}

/// The index of the first CLI record matching `matches`.
fn position(calls: &[Value], matches: impl Fn(&Value) -> bool) -> Option<usize> {
    calls.iter().position(matches)
}

fn port_of(url: &str) -> u16 {
    url.rsplit(':')
        .next()
        .and_then(|port| port.trim_end_matches('/').parse().ok())
        .expect("the front door URL names its port")
}

/// Whether a connection to the front door is refused, as against answered or timed out.
fn front_door_refuses(daemon: &gobby_test_support::full_daemon::FullDaemon) -> bool {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port_of(&daemon.front_door())));
    matches!(
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(2)),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

/// Whether `port` on the loopback address can be bound, so no process still listens on it.
fn port_is_free(port: u64) -> bool {
    u16::try_from(port)
        .ok()
        .is_some_and(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
}

/// The incomplete-generation count `gobby status` prints in its admission line.
pub(super) fn printed_incomplete(text: &str) -> Option<u64> {
    let line = text
        .lines()
        .find(|line| line.contains("Worker admission"))?;
    let (before, _) = line.split_once(" incomplete)")?;
    before.rsplit(' ').next()?.parse().ok()
}

/// Seeds a home whose barrier fails in every generation and waits for two incomplete ones. The
/// proxy route's classification raises in the worker; the native one cannot record its fence.
pub(super) fn repeating_sealed_barrier(
    directives: Value,
    seed_commands: Vec<Vec<&'static str>>,
    hooks_backend: Option<RouteBackend>,
) -> (gobby_test_support::full_daemon::FullDaemon, Value) {
    let in_worker = hooks_backend == Some(RouteBackend::Proxy);
    let daemon = start(Case {
        directives,
        park: if in_worker {
            raise_at_classification(false)
        } else {
            Value::Null
        },
        seed_commands,
        hooks_backend,
        spoil_fence: !in_worker,
        ..Case::default()
    });
    if !in_worker {
        assert_spoiled_generations(&daemon, 1);
        assert_spoiled_generations(&daemon, 2);
    }
    let block = two_incomplete_generations(&daemon);
    let home = home_of(&daemon);
    let pid_file = std::fs::read_to_string(home.join("gobby.pid")).unwrap_or_default();
    assert_eq!(
        pid_file.trim().parse::<u32>().ok(),
        Some(daemon.daemon_pid()),
        "the home's pid file names this run's gdaemon before any stop or restart"
    );
    (daemon, block)
}

/// Waits until a respawned worker's generation is unbound, the window in which the gate answers
/// the protected-run probe itself.
pub(super) fn a_worker_unbound(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
) -> Option<String> {
    let mut state = None;
    wait_until(WAIT, || {
        state = admission_state(daemon);
        state.as_deref() == Some("unbound")
    });
    state
}

/// The highest boot index a held marker may carry while the barrier keeps failing.
const MAX_BOOTS: usize = 64;

/// Arms the hold, waits for the first worker started after it to reach its held barrier drain,
/// and returns `/api/health`'s answer there. Arming only after two incomplete generations keeps
/// the count independent of which spawn the hold lands on.
fn an_armed_worker_pending(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
) -> Option<(u16, Value)> {
    let home = home_of(daemon);
    std::fs::write(home.join(ARMED), "").expect("arm the barrier drain hold");
    assert!(
        wait_until(WAIT, || {
            (1..=MAX_BOOTS).any(|boot| held(&home, boot, HELD_STEP).exists())
        }),
        "a worker started after the arming reached its held barrier drain"
    );
    get(daemon, "/api/health")
}

/// Asserts that the stop sent its shutdown request, which got the gate's 503, then took the
/// signal path, that the daemon stopped on its SIGTERM with no kill, and that its front door now
/// refuses connections.
pub(super) fn assert_stopped_on_the_signal_path(
    daemon: &gobby_test_support::full_daemon::FullDaemon,
    stop: &std::process::Output,
) {
    let text = output_text(stop);
    assert!(stop.status.success(), "the stop completes: {text}");
    let calls = json_lines(&home_of(daemon), CLI_LOG);
    let shutdown = position(&calls, |call| {
        call["path"] == json!(SHUTDOWN)
            && call["status"] == json!(503)
            && call["gated"] == json!(true)
    });
    let signalled = position(&calls, |call| call["kind"] == json!("signal_stop"));
    assert!(
        shutdown.is_some() && signalled.is_some() && shutdown < signalled,
        "the shutdown request got the gate's 503, then the CLI took the signal path: \
         {calls:?}\n{text}"
    );
    assert!(
        refused_then_signalled(&calls, &[SHUTDOWN]),
        "no shutdown request was served: {calls:?}"
    );
    assert!(
        text.contains("Daemon stopped (") && !text.contains("Force killed"),
        "the daemon stopped on its SIGTERM, with no kill: {text}"
    );
    // gdaemon is the harness's unreaped child, so its pid outlives it; the refused connection to
    // its front door is the observable stop.
    assert!(
        front_door_refuses(daemon),
        "the daemon is stopped: its front door refuses connections"
    );
}

/// A barrier that fails in every generation is loud: `/api/health` and a gated write's 503 name
/// the failing slot and the count, and `gobby status` prints them. While a generation is unbound
/// the gate answers the protected-run probe with its 503, and its fresh supervisor has never
/// seen a worker it opened exit, so a plain `gobby stop` is refused with the earlier-worker
/// explanation and the override. The next worker is then held at its barrier drain, bound and
/// pending, so `/api/health` answers 200 and `gobby stop --force` sends its shutdown request,
/// which gets the gate's 503 before the CLI takes the signal path and the daemon stops on its
/// SIGTERM. Every write is refused throughout.
#[test]
fn a_repeating_sealed_barrier_refuses_a_plain_stop_and_a_forced_stop_takes_the_signal_path() {
    let Some(_url) = test_hub() else { return };
    let (daemon, _) = repeating_sealed_barrier(
        json!({"hold": {"step": HELD_STEP, "armed": ARMED}}),
        Vec::new(),
        Some(RouteBackend::Proxy),
    );
    let state = a_worker_unbound(&daemon);
    assert_eq!(
        state.as_deref(),
        Some("unbound"),
        "a respawned worker's generation is unbound"
    );
    let plain = gobby_cli(&daemon, &["stop"]);
    assert!(
        refused_for_an_earlier_worker(&plain),
        "a plain gobby stop is refused for a possible earlier worker and names --force: {}",
        output_text(&plain)
    );
    let write = probe_write(&daemon);
    assert!(
        gated(&write),
        "the refused stop left the daemon gated: {write:?}"
    );
    let health = an_armed_worker_pending(&daemon);
    assert_eq!(
        health.as_ref().map(|(status, _)| *status),
        Some(200),
        "the bound, pending generation forwards /api/health: {health:?}"
    );
    let block = health
        .as_ref()
        .map(|(_, body)| body["gdaemon"]["admission"].clone())
        .unwrap_or_default();
    assert_eq!(
        block["state"],
        json!("pending"),
        "the held generation is pending: {block}"
    );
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
    assert!(
        printed_incomplete(&text).unwrap_or(0) >= 2,
        "gobby status prints the incomplete-generation count: {text}"
    );
    let forced = gobby_cli(&daemon, &["stop", "--force"]);
    assert_stopped_on_the_signal_path(&daemon, &forced);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Once a generation is bound and pending, the gate forwards the protected-run probe and the
/// bound worker answers it from storage, which holds every cron run, an earlier supervisor's
/// included; so a plain `gobby stop` goes through: its shutdown request gets the gate's 503 and
/// it stops the daemon on the signal path.
#[test]
fn a_bound_pending_worker_answers_the_protected_run_probe_so_a_plain_stop_goes_through() {
    let Some(_url) = test_hub() else { return };
    let (daemon, _) = repeating_sealed_barrier(
        json!({"hold": {"step": HELD_STEP, "armed": ARMED}}),
        Vec::new(),
        Some(RouteBackend::Proxy),
    );
    let health = an_armed_worker_pending(&daemon);
    assert_eq!(
        health.as_ref().map(|(status, _)| *status),
        Some(200),
        "the bound, pending generation forwards /api/health: {health:?}"
    );
    let plain = gobby_cli(&daemon, &["stop"]);
    let calls = json_lines(&home_of(&daemon), CLI_LOG);
    assert!(
        calls
            .iter()
            .any(|call| call["path"] == json!(PROTECTED_RUNS) && call["status"] == json!(200)),
        "the bound worker answered the protected-run probe: {calls:?}"
    );
    assert_stopped_on_the_signal_path(&daemon, &plain);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// With every write refused by a barrier that keeps failing, a plain `gobby restart` is refused
/// for a possible earlier worker and names the override, stopping nothing. `gobby restart
/// --force` completes: any restart request it sends gets the gate's 503, it stops the daemon on
/// the signal path and then runs its start half through to the launch, which the CLI wrapper
/// records instead of starting a daemon the harness does not own.
/// No write is served at any point.
#[test]
fn a_repeating_sealed_barrier_refuses_a_plain_restart_and_a_forced_restart_completes() {
    let Some(_url) = test_hub() else { return };
    // The restart's start half proves the managed sandbox only when a sandbox is enabled.
    let (daemon, _) = repeating_sealed_barrier(
        Value::Null,
        vec![vec![
            "config",
            "agent_sandbox.enabled=false",
            "web_chat_sandbox.enabled=false",
        ]],
        None,
    );
    let home = home_of(&daemon);
    let bootstrap = read_json(&home.join("bootstrap.yaml"));
    let ports = [
        bootstrap["daemon_port"].as_u64().unwrap_or(0),
        bootstrap["websocket_port"].as_u64().unwrap_or(0),
    ];
    let plain = gobby_cli(&daemon, &["restart"]);
    let plain_text = output_text(&plain);
    let plain_calls = json_lines(&home, CLI_LOG);
    let write_after_plain = probe_write(&daemon);
    let forced = gobby_cli(&daemon, &["restart", "--force"]);
    let text = output_text(&forced);
    let calls = json_lines(&home, CLI_LOG);
    let write_after_restart = probe_write(&daemon);
    let freed = ports.map(port_is_free);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    assert!(
        refused_for_an_earlier_worker(&plain),
        "a plain gobby restart is refused for a possible earlier worker and names --force: \
         {plain_text}"
    );
    assert!(
        !plain_calls
            .iter()
            .any(|call| call["kind"] == json!("signal_stop")),
        "the refused restart stopped nothing: {plain_calls:?}"
    );
    assert!(
        gated(&write_after_plain),
        "the refused restart left the daemon gated: {write_after_plain:?}"
    );
    assert!(
        forced.status.success(),
        "gobby restart --force completes: {calls:?}\n{text}"
    );
    let forced_calls = &calls[plain_calls.len()..];
    assert!(
        refused_then_signalled(forced_calls, &[RESTART, SHUTDOWN]),
        "the forced restart's restart and shutdown requests were never served and it took the \
         signal path: {forced_calls:?}\n{text}"
    );
    assert_eq!(
        freed,
        [true, true],
        "the stop freed the HTTP and WebSocket ports {ports:?}"
    );
    let order: Vec<&Value> = forced_calls
        .iter()
        .map(|call| &call["kind"])
        .filter(|kind| *kind == "signal_stop" || *kind == "start_launch")
        .collect();
    assert_eq!(
        order,
        [&json!("signal_stop"), &json!("start_launch")],
        "the forced restart stopped on the signal path, then launched its start: \
         {forced_calls:?}\n{text}"
    );
    assert!(
        write_after_restart.is_none(),
        "no write is served after the restart either: {write_after_restart:?}"
    );
}
