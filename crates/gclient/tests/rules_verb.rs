use serde_json::{json, Value};
use tempfile::TempDir;

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

/// A row as the rule routes return it, with more fields than the CLI prints.
fn rule() -> Value {
    json!({
        "id": "69b61d36-6f54-4af4-b6a5-d502013a64b1",
        "name": "cli-v5a-rule",
        "description": null,
        "event": "stop",
        "group": "cli-v5a",
        "when": "False",
        "match": null,
        "effects": [{"type": "block", "reason": "cli-v5a"}],
        "audience": null,
        "agent_scope": null,
        "enabled": true,
        "priority": 100,
        "source": "installed",
        "tags": ["synthetic"],
        "project_id": null,
        "warnings": [],
    })
}

async fn run_in(daemon: &MockDaemon, arguments: &[&str]) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    run(&arguments, cwd.path(), &client).await
}

/// Replays a recorded case. `exchange` is the one read it may make and the reply to it;
/// without one, it must stay off the network.
async fn replay(case_name: &str, exchange: Option<(&str, u16, Value)>) {
    let golden = CliGolden::load(case_name).expect("recorded rules case");
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and arguments");
    assert_eq!(group, "rules");
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let daemon = MockDaemon::start("operator").await;
    let mut expected = Vec::new();
    if let Some((target, status, body)) = exchange {
        daemon.enqueue("GET", target, status, body);
        expected.push(("GET".to_string(), target.to_string()));
    }
    let output = run_in(&daemon, &arguments).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let sent: Vec<_> = daemon
        .requests()
        .into_iter()
        .map(|request| (request.method, request.target))
        .collect();
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn list_matches_recorded_cli() {
    replay(
        "cli_v5a_rules_list",
        Some((
            "/api/rules?group=cli-v5a",
            200,
            json!({"status": "success", "count": 1, "rules": [rule()]}),
        )),
    )
    .await;
}

#[tokio::test]
async fn show_matches_recorded_cli_and_prefers_the_working_project() {
    let target = format!("/api/rules/cli-v5a-rule?project_id={PROJECT}");
    replay(
        "cli_v5a_rules_show",
        Some((&target, 200, json!({"status": "success", "rule": rule()}))),
    )
    .await;
}

#[tokio::test]
async fn show_unknown_matches_recorded_cli() {
    let target = format!("/api/rules/cli-v5a-absent-rule?project_id={PROJECT}");
    replay(
        "cli_v5a_rules_show_unknown",
        Some((
            &target,
            404,
            json!({"detail": "Rule 'cli-v5a-absent-rule' not found"}),
        )),
    )
    .await;
}

#[tokio::test]
async fn help_matches_recorded_cli() {
    replay("cli_v5a_rules_help", None).await;
}

#[tokio::test]
async fn unknown_option_matches_recorded_cli() {
    replay("cli_v5a_rules_list_unknown_option", None).await;
}

#[tokio::test]
async fn unknown_subcommand_matches_recorded_cli() {
    replay("cli_v5a_rules_unknown_subcommand", None).await;
}

#[tokio::test]
async fn list_filters_reach_the_route_and_an_empty_list_says_so() {
    for (arguments, target) in [
        (&["list"][..], "/api/rules"),
        (&["list", "-e", "stop"], "/api/rules?event=stop"),
        (
            &["list", "--group", "g", "--enabled"],
            "/api/rules?group=g&enabled=true",
        ),
        (&["list", "--disabled"], "/api/rules?enabled=false"),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue(
            "GET",
            target,
            200,
            json!({"status": "success", "count": 0, "rules": []}),
        );
        let output = run_in(&daemon, arguments).await;
        assert_eq!(
            output,
            OperatorOutput {
                exit: 0,
                stdout: "No rules found.\n".into(),
                stderr: String::new(),
            },
            "{arguments:?}"
        );
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1, "{arguments:?}");
        assert_eq!(requests[0].target, target);
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer operator")
        );
    }
}

#[tokio::test]
async fn json_prints_only_the_fields_the_python_cli_prints() {
    let summary = json!({
        "name": "cli-v5a-rule", "event": "stop", "group": "cli-v5a", "enabled": true,
        "priority": 100, "source": "installed", "description": null,
    });
    let mut detail = summary.clone();
    detail["when"] = json!("False");
    detail["match"] = Value::Null;
    detail["effects"] = json!([{"type": "block", "reason": "cli-v5a"}]);
    detail["tags"] = json!(["synthetic"]);
    for (arguments, target, reply, expected) in [
        (
            &["list", "--json"][..],
            "/api/rules",
            json!({"status": "success", "count": 1, "rules": [rule()]}),
            json!({"rules": [summary], "count": 1}),
        ),
        (
            &["show", "cli-v5a-rule", "--json"],
            "/api/rules/cli-v5a-rule",
            json!({"status": "success", "rule": rule()}),
            detail,
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue("GET", target, 200, reply);
        let output = run_in(&daemon, arguments).await;
        assert_eq!(
            (output.exit, output.stderr.as_str()),
            (0, ""),
            "{arguments:?}"
        );
        let printed: Value = serde_json::from_str(&output.stdout).expect("JSON output");
        assert_eq!(printed, expected, "{arguments:?}");
    }
}
