use std::process::Stdio;

use gobby_client::command::operator::{OperatorClient, OperatorOutput};
use gobby_client::command::sessions;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

const DELETE: &str = "/api/sessions/operator/delete";
const TERMINATE: &str = "/api/mcp/gobby-sessions/tools/terminate_terminal";
const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const UNKNOWN: &str = "a3110000-0000-4000-8000-000000000099";
const TERMINAL: &str = "a3110000-0000-4000-8000-000000000002";

async fn invoke(daemon: &MockDaemon, args: &[String]) -> OperatorOutput {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    sessions::run(args, cwd.path(), &client).await
}

#[tokio::test]
async fn confirmed_delete_matches_python_and_dispatches_once() {
    let case = CliGolden::load("cli_v3_sessions_delete_confirmed").expect("recorded command");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", DELETE, 200, json!({"session_id": SESSION}));

    let output = invoke(&daemon, &case.invocation.argv[1..]).await;

    case.assert_output(
        output.exit,
        &output.stdout.replace(SESSION, "@uuid:1@"),
        &output.stderr,
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, DELETE);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(requests[0].body, Some(json!({"reference": SESSION})));
}

#[tokio::test]
async fn unknown_delete_matches_python_silent_exit() {
    let case = CliGolden::load("cli_v3_sessions_delete_unknown").expect("recorded command");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        DELETE,
        404,
        json!({"detail": {"code": "session_reference_not_found"}}),
    );

    let output = invoke(&daemon, &case.invocation.argv[1..]).await;

    case.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, DELETE);
    assert_eq!(requests[0].body, Some(json!({"reference": UNKNOWN})));
}

#[tokio::test]
async fn delete_decline_makes_no_request() {
    let home = tempfile::tempdir().expect("isolated home");
    let binary = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &binary).expect("copy operator binary");
    let daemon = MockDaemon::start("operator").await;
    let mut child = Command::new(binary)
        .args(["sessions", "delete", SESSION])
        .current_dir(home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DAEMON_URL", daemon.url())
        .env_remove("GOBBY_PANE_ID")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start native CLI");
    let sent = child
        .stdin
        .take()
        .expect("input pipe")
        .write_all(b"n\n")
        .await;
    if let Err(error) = sent {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    let output = child.wait_with_output().await.expect("collect native CLI");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stdout,
        b"Are you sure you want to delete this session? [y/N]: "
    );
    assert_eq!(output.stderr, b"Aborted!\n");
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn terminal_unknown_matches_python_inner_failure() {
    let case =
        CliGolden::load("cli_v3_sessions_terminate_terminal_unknown").expect("recorded command");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        TERMINATE,
        200,
        json!({"success": true, "result": {
            "success": false,
            "error": format!("Terminal or session '{UNKNOWN}' not found"),
            "error_code": "not_found",
        }}),
    );

    let output = invoke(&daemon, &case.invocation.argv[1..]).await;

    case.assert_output(
        output.exit,
        &output.stdout,
        &output.stderr.replace(UNKNOWN, "@uuid:1@"),
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, TERMINATE);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(requests[0].body, Some(json!({"reference": UNKNOWN})));
}

#[tokio::test]
async fn terminal_unknown_option_matches_python_without_request() {
    let case = CliGolden::load("cli_v3_sessions_terminate_terminal_unknown_option")
        .expect("recorded command");
    let daemon = MockDaemon::start("operator").await;

    let output = invoke(&daemon, &case.invocation.argv[1..]).await;

    case.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn terminal_success_formats_text_and_python_json() {
    for as_json in [false, true] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue(
            "POST",
            TERMINATE,
            200,
            json!({"success": true, "result": {
                "success": true, "terminal_id": TERMINAL, "state": "exited",
            }}),
        );
        let mut args = ["terminate-terminal", SESSION].map(str::to_owned).to_vec();
        if as_json {
            args.push("--json".into());
        }

        let output = invoke(&daemon, &args).await;

        let expected = if as_json {
            format!(
                "{{\"success\": true, \"terminal_id\": \"{TERMINAL}\", \"state\": \"exited\"}}\n"
            )
        } else {
            format!("Terminated terminal {TERMINAL}.\n")
        };
        assert_eq!(output.exit, 0);
        assert_eq!(output.stdout, expected);
        assert!(output.stderr.is_empty());
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, TERMINATE);
        assert_eq!(requests[0].body, Some(json!({"reference": SESSION})));
    }
}
