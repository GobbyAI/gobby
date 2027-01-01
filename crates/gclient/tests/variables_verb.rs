use crate::command::operator::{cli_golden::CliGolden, OperatorOutput};
use crate::command::operator_dispatch::{run, OperatorContext};
use crate::mock_daemon::{MockDaemon, RequestRecord};
use gobby_core::pid_file::{claim_pid_file, Role};
use serde_json::{json, Value};

const SESSION: &str = "c5a00000-0000-4000-8000-000000000002";
const MISSING: &str = "c5a00000-0000-4000-8000-0000000000fe";

async fn invoke(
    arguments: &[String],
    current_session: Option<&str>,
    reply: Option<(&str, u16, Value)>,
) -> (OperatorOutput, Vec<RequestRecord>) {
    let daemon = MockDaemon::start("operator").await;
    if let Some((target, status, body)) = reply {
        daemon.enqueue("POST", target, status, body);
    }
    let home = tempfile::tempdir().expect("isolated Gobby home");
    let _claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon PID file")
        .expect("fixture daemon PID file available");
    std::fs::write(home.path().join("bootstrap.yaml"), "api_key: operator\n")
        .expect("write mock daemon credential");
    let context = OperatorContext {
        config_path: None,
        cwd: home.path().to_path_buf(),
        gobby_home: home.path().to_path_buf(),
        bin_dir: home.path().join("bin"),
        search_path: None,
        session: current_session.map(str::to_owned),
        daemon_url: Some(daemon.url().to_string()),
        cargo_target_dir: None,
    };
    (run(arguments, &context).await, daemon.requests())
}

async fn replay(case: &str, endpoint: Option<(&str, &str, Value, Value)>) {
    let golden = CliGolden::load(&format!("cli_v5a_variables_{case}")).expect("recorded case");
    let route = endpoint
        .as_ref()
        .map(|(session, verb, _, _)| format!("/api/sessions/{session}/variables/{verb}"));
    let reply = route
        .as_ref()
        .zip(endpoint.as_ref())
        .map(|(route, (_, _, _, reply))| (route.as_str(), 200, reply.clone()));
    let (output, requests) = invoke(&golden.invocation.argv, None, reply).await;
    let mask = |text: &str| match &endpoint {
        Some((session, _, _, _)) => text.replace(session, "@uuid:1@"),
        None => text.to_owned(),
    };
    golden.assert_output(output.exit, &mask(&output.stdout), &mask(&output.stderr));

    if let Some((_, _, body, _)) = endpoint {
        let [request] = requests.as_slice() else {
            panic!("expected one variable request, received {}", requests.len());
        };
        assert_eq!(request.method, "POST");
        assert_eq!(Some(request.target.as_str()), route.as_deref());
        assert_eq!(request.body.as_ref(), Some(&body));
    } else {
        assert!(requests.is_empty());
    }
}

#[tokio::test]
async fn help_matches_recorded_cli() {
    replay("help", None).await;
}

#[tokio::test]
async fn unknown_subcommand_matches_recorded_cli() {
    replay("unknown_subcommand", None).await;
}

#[tokio::test]
async fn get_matches_recorded_cli() {
    replay(
        "get",
        Some((
            SESSION,
            "get",
            json!({"name": "cli_v5a_flag"}),
            json!({"success": true, "session_id": SESSION, "variable": "cli_v5a_flag",
                   "value": true, "exists": true, "scope": "session"}),
        )),
    )
    .await;
}

#[tokio::test]
async fn get_unknown_session_matches_recorded_cli() {
    replay(
        "get_unknown_session",
        Some((
            MISSING,
            "get",
            json!({"name": "cli_v5a_flag"}),
            json!({"success": false, "error": format!("Session '{MISSING}' not found")}),
        )),
    )
    .await;
}

#[tokio::test]
async fn set_matches_recorded_cli() {
    replay(
        "set",
        Some((
            SESSION,
            "set",
            json!({"name": "cli_v5a_written", "value": true}),
            json!({"success": true, "value": true, "scope": "session"}),
        )),
    )
    .await;
}

#[tokio::test]
async fn set_unknown_session_matches_recorded_cli() {
    replay(
        "set_unknown_session",
        Some((
            MISSING,
            "set",
            json!({"name": "cli_v5a_flag", "value": true}),
            json!({"success": false, "error": format!("Session '{MISSING}' not found")}),
        )),
    )
    .await;
}

#[tokio::test]
async fn get_uses_current_session_and_hides_server_error_body() {
    let arguments = ["variables", "get", "flag"].map(str::to_owned);
    let route = format!("/api/sessions/{SESSION}/variables/get");
    let (output, requests) = invoke(
        &arguments,
        Some(SESSION),
        Some((
            &route,
            500,
            json!({"detail": "synthetic private backend text"}),
        )),
    )
    .await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
    assert!(!output.stderr.contains("synthetic private backend text"));
    let [request] = requests.as_slice() else {
        panic!("expected one variable request, received {}", requests.len());
    };
    assert_eq!(request.target, route);
    assert_eq!(request.body, Some(json!({"name": "flag"})));
}
