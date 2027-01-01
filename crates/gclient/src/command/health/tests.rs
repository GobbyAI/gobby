use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::report;
use crate::command::daemon_probe::{
    wait_until_ready, wait_until_stopped, StartupFailure, StartupLine,
};
use crate::command::operator::{cli_golden::CliGolden, OperatorClient};
use crate::command::operator_dispatch::{self, OperatorContext};
use crate::mock_daemon::MockDaemon;

const STARTUP_PROGRESS: &str = "/api/admin/startup-progress";

fn context(home: &Path, daemon_url: &str) -> OperatorContext {
    OperatorContext {
        config_path: None,
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon_url.to_string()),
        cargo_target_dir: None,
    }
}

#[tokio::test]
async fn goldens_replay() {
    let home = tempfile::tempdir().expect("temporary Gobby home");
    let daemon = MockDaemon::start("operator").await;
    let context = context(home.path(), daemon.url());

    let unknown = CliGolden::load("cli_v1a_health_unknown_option").expect("unknown option golden");
    let unknown_output = operator_dispatch::run(&unknown.invocation.argv, &context).await;
    unknown.assert_output(
        unknown_output.exit,
        &unknown_output.stdout,
        &unknown_output.stderr,
    );
    assert!(daemon.requests().is_empty(), "usage errors must be local");

    daemon.shutdown().await;
    let stopped = CliGolden::load("cli_v1a_health_not_running").expect("stopped daemon golden");
    let stopped_output = operator_dispatch::run(&stopped.invocation.argv, &context).await;
    stopped.assert_output(
        stopped_output.exit,
        &stopped_output.stdout,
        &stopped_output.stderr,
    );
}

#[tokio::test]
async fn health_reports_worker_admission_and_degraded_services() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    daemon.enqueue(
        "GET",
        "/api/health",
        200,
        json!({
            "status": "degraded",
            "hook_runtime": {"state": "stale", "detail": "requires an update"},
            "degraded_services": ["index", "queue"],
            "gdaemon": {"admission": {
                "generation": 7, "state": "sealed", "incomplete_generations": 2,
                "failing_slot": "fixture_slot"
            }}
        }),
    );
    let output = report(&client).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        concat!(
            "  Worker admission sealed (generation 7, 2 incomplete), failing slot fixture_slot\n",
            "Gobby daemon: degraded\n",
            "  Degraded services: index, queue\n",
            "  Hook runtime state: stale\n",
            "  Hook runtime detail: requires an update\n",
        )
    );
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn health_accepts_an_ok_health_reply_without_admission() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    daemon.enqueue("GET", "/api/health", 200, json!({"status": "ok"}));
    let output = report(&client).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "Gobby daemon: healthy (daemon API)\n");
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn health_reports_typed_admission_from_a_503() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    daemon.enqueue(
        "GET",
        "/api/health",
        503,
        json!({
            "status": "unavailable",
            "backend": {"state": "standby", "target": "127.0.0.1:60887"},
            "gdaemon": {"admission": {
                "generation": 7, "state": "sealed", "incomplete_generations": 2
            }},
            "detail": "fixture backend text that should stay hidden"
        }),
    );
    let output = report(&client).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        concat!(
            "  Worker admission sealed (generation 7, 2 incomplete)\n",
            "Gobby daemon: standby (another daemon holds the runtime lease)\n"
        )
    );
    assert!(output.stderr.is_empty());
}

fn queue_backend_state(daemon: &MockDaemon, state: &str, wait: &str) {
    daemon.enqueue(
        "GET",
        STARTUP_PROGRESS,
        503,
        json!({"status": "unavailable", "backend": {
            "state": state, "target": "127.0.0.1:60887", "wait": wait
        }}),
    );
}

#[tokio::test]
async fn startup_states_print_once() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    queue_backend_state(&daemon, "starting", "bootstrapping");
    queue_backend_state(&daemon, "starting", "checking the worker");
    queue_backend_state(&daemon, "down", "waiting for retry");
    let mut lines = Vec::new();
    let failure = wait_until_ready(
        &client,
        Duration::from_secs(3),
        Duration::from_secs(1),
        || false,
        |kind, line| lines.push((kind, line.to_string())),
    )
    .await
    .expect_err("unavailable daemon must time out");
    assert!(matches!(failure, StartupFailure::TimedOut { .. }));
    assert!(failure.to_string().contains(
        "last reported backend state 'down' at 127.0.0.1:60887; last reported wait: waiting for retry"
    ));
    assert_eq!(
        lines,
        [
            (StartupLine::Waiting, "waiting for startup readiness: backend state 'starting' at 127.0.0.1:60887, waiting: bootstrapping".into()),
            (StartupLine::Waiting, "waiting for startup readiness: backend state 'down' at 127.0.0.1:60887, waiting: waiting for retry".into()),
        ]
    );
}

#[tokio::test]
async fn the_lease_window_is_not_a_failure() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    queue_backend_state(&daemon, "standby", "acquiring the runtime lease");
    daemon.enqueue("GET", STARTUP_PROGRESS, 200, json!({"done": true}));
    let mut lines = Vec::new();
    let ready = wait_until_ready(
        &client,
        Duration::from_secs(3),
        Duration::from_secs(1),
        || false,
        |kind, line| lines.push((kind, line.to_string())),
    )
    .await;
    assert!(
        ready.is_ok(),
        "initial standby must keep polling: {ready:?}"
    );
    assert_eq!(daemon.requests().len(), 2);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].0, StartupLine::Waiting);

    queue_backend_state(&daemon, "standby", "acquiring the runtime lease");
    queue_backend_state(&daemon, "standby", "acquiring the runtime lease");
    let failure = wait_until_ready(
        &client,
        Duration::from_secs(3),
        Duration::from_millis(100),
        || false,
        |_, _| {},
    )
    .await
    .expect_err("persistent standby must be refused");
    assert!(matches!(failure, StartupFailure::Standby));
    assert_eq!(daemon.requests().len(), 4);
}

#[tokio::test]
async fn stop_wait_requires_connection_refusal() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    daemon.enqueue("GET", "/api/health", 503, json!({"status": "unavailable"}));
    let failure = wait_until_stopped(&client, Duration::from_millis(750))
        .await
        .expect_err("a daemon answering 503 is still listening");
    assert_eq!(failure.timeout, Duration::from_millis(750));
    assert!(!daemon.requests().is_empty());

    daemon.shutdown().await;
    let stopped = wait_until_stopped(&client, Duration::from_secs(2)).await;
    assert!(
        stopped.is_ok(),
        "the closed listener must be reported: {stopped:?}"
    );
}
