use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    let target = format!("/api/rules/cli-v5a-rule/detail?project_id={PROJECT}");
    replay(
        "cli_v5a_rules_show",
        Some((&target, 200, json!({"status": "success", "rule": rule()}))),
    )
    .await;
}

#[tokio::test]
async fn show_unknown_matches_recorded_cli() {
    let target = format!("/api/rules/cli-v5a-absent-rule/detail?project_id={PROJECT}");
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

/// Replays a recorded toggle, which must make one write in the working project.
async fn replay_toggle(case_name: &str, name: &str, enabled: bool, status: u16, reply: Value) {
    let golden = CliGolden::load(case_name).expect("recorded rules case");
    let arguments: Vec<&str> = golden.invocation.argv[1..]
        .iter()
        .map(String::as_str)
        .collect();
    let target = format!("/api/rules/{name}/toggle?project_id={PROJECT}");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("PUT", &target, status, reply);
    let output = run_in(&daemon, &arguments).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1, "{case_name}");
    assert_eq!(requests[0].method, "PUT", "{case_name}");
    assert_eq!(requests[0].target, target);
    assert_eq!(requests[0].body, Some(json!({"enabled": enabled})));
}

#[tokio::test]
async fn toggles_match_recorded_cli() {
    for (case_name, name, enabled) in [
        ("cli_v5a_rules_enable", "cli-v5a-enable-target", true),
        ("cli_v5a_rules_disable", "cli-v5a-disable-target", false),
    ] {
        let reply = json!({"status": "success", "rule": rule()});
        replay_toggle(case_name, name, enabled, 200, reply).await;
    }
}

#[tokio::test]
async fn unknown_toggles_match_recorded_cli() {
    for (case_name, enabled) in [
        ("cli_v5a_rules_enable_unknown", true),
        ("cli_v5a_rules_disable_unknown", false),
    ] {
        let reply = json!({"detail": "Rule 'cli-v5a-absent-rule' not found"});
        replay_toggle(case_name, "cli-v5a-absent-rule", enabled, 404, reply).await;
    }
}

#[tokio::test]
async fn a_refused_toggle_prints_the_daemon_reason() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "PUT",
        &format!("/api/rules/cli-v5a-rule/toggle?project_id={PROJECT}"),
        403,
        json!({"detail": "synthetic refusal"}),
    );
    assert_eq!(
        run_in(&daemon, &["disable", "cli-v5a-rule"]).await,
        OperatorOutput {
            exit: 1,
            stdout: String::new(),
            stderr: "Error toggling rule: HTTP 403: synthetic refusal\n".into(),
        }
    );
}

/// Runs a toggle against a daemon that fails it with exactly this body.
async fn failed_with(body: &'static str) -> OperatorOutput {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw daemon");
    let url = format!("http://{}", listener.local_addr().expect("raw daemon"));
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("toggle request");
        let mut request = Vec::new();
        while !request.ends_with(br#"{"enabled":false}"#) {
            let read = stream.read_buf(&mut request).await.expect("request bytes");
            assert_ne!(read, 0, "request ended early");
        }
        let head = format!(
            "HTTP/1.1 500 Internal Server Error\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let reply = head + body;
        stream.write_all(reply.as_bytes()).await.expect("raw reply");
    });
    let client = OperatorClient::new(&url, Some("operator")).expect("operator client");
    let arguments = ["disable".to_owned(), "cli-v5a-rule".to_owned()];
    run(&arguments, project_dir().path(), &client).await
}

#[tokio::test]
async fn a_failed_toggle_prints_a_non_json_body_escaped() {
    assert_eq!(
        failed_with("synthetic\u{1b} failure").await,
        OperatorOutput {
            exit: 1,
            stdout: String::new(),
            stderr: "Error toggling rule: HTTP 500: synthetic\\u{1b} failure\n".into(),
        }
    );
}

#[tokio::test]
async fn a_failed_toggle_without_a_body_prints_only_the_status() {
    assert_eq!(
        failed_with("").await,
        OperatorOutput {
            exit: 1,
            stdout: String::new(),
            stderr: "Error toggling rule: HTTP 500\n".into(),
        }
    );
}

#[tokio::test]
async fn a_toggle_without_a_daemon_reports_no_success() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed port");
    let url = format!("http://{}", listener.local_addr().expect("closed port"));
    drop(listener);
    let client = OperatorClient::new(&url, Some("operator")).expect("operator client");
    let arguments = ["enable".to_owned(), "cli-v5a-rule".to_owned()];
    assert_eq!(
        run(&arguments, project_dir().path(), &client).await,
        OperatorOutput {
            exit: 3,
            stdout: String::new(),
            stderr: "daemon request failed\n".into(),
        }
    );
}

#[tokio::test]
async fn toggle_help_stays_off_the_network() {
    for (verb, summary) in [("enable", "Enable a rule."), ("disable", "Disable a rule.")] {
        let daemon = MockDaemon::start("operator").await;
        assert_eq!(
            run_in(&daemon, &[verb, "--help"]).await,
            OperatorOutput {
                exit: 0,
                stdout: format!(
                    "Usage: gobby rules {verb} [OPTIONS] NAME\n\n  {summary}\n\nOptions:\n  \
                     --help  Show this message and exit.\n"
                ),
                stderr: String::new(),
            }
        );
        assert!(daemon.requests().is_empty(), "{verb}");
    }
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

/// `label` followed by a terminal control and a bidi override.
fn raw(label: &str) -> String {
    format!("{label}\u{1b}\u{202e}")
}

/// `raw(label)` as a terminal may show it.
fn shown(label: &str) -> String {
    format!(r"{label}\u{{1b}}\u{{202e}}")
}

#[tokio::test]
async fn list_escapes_daemon_text() {
    let mut row = rule();
    for field in ["name", "group", "event"] {
        row[field] = json!(raw(field));
    }
    row["description"] = json!(raw("text") + "\n  on   forged");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/rules",
        200,
        json!({"count": 1, "rules": [row]}),
    );
    let (name, group) = (shown("name"), shown("group"));
    let (event, text) = (shown("event"), shown("text"));
    assert_eq!(
        run_in(&daemon, &["list"]).await,
        OperatorOutput {
            exit: 0,
            stdout: format!("  on   {name} [{group}]  ({event}) - {text}\\n  on   forged\n"),
            stderr: String::new(),
        }
    );
}

#[tokio::test]
async fn show_escapes_daemon_text() {
    let mut row = rule();
    for field in ["name", "event", "group", "source", "when"] {
        row[field] = json!(raw(field));
    }
    row["description"] = json!(raw("text") + "\nEnabled: False");
    row["priority"] = json!([raw("priority")]);
    row["tags"] = json!([raw("first"), raw("second")]);
    row["effects"] = json!([{"reason": raw("reason")}]);
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", "/api/rules/", 200, json!({"rule": row}));
    let expected = [
        format!("Name: {}", shown("name")),
        format!("Description: {}\\nEnabled: False", shown("text")),
        format!("Event: {}", shown("event")),
        format!("Group: {}", shown("group")),
        "Enabled: True".into(),
        r#"Priority: ["priority\u001b\u{202e}"]"#.into(),
        format!("Source: {}", shown("source")),
        format!("When: {}", shown("when")),
        format!("Tags: {}, {}", shown("first"), shown("second")),
        "Effects: [\n  {\n    \"reason\": \"reason\\u001b\\u202e\"\n  }\n]\n".into(),
    ];
    assert_eq!(
        run_in(&daemon, &["show", "cli-v5a-rule"]).await,
        OperatorOutput {
            exit: 0,
            stdout: expected.join("\n"),
            stderr: String::new(),
        }
    );
}

#[tokio::test]
async fn named_rules_are_escaped_in_every_answer() {
    let (name, reason) = (shown("rule"), shown("reason"));
    let missing = format!("Rule not found: {name}\n");
    let refusal = format!("Error toggling rule: HTTP 403: {reason}\n");
    for (verb, method, status, exit, stdout, stderr) in [
        (
            "enable",
            "PUT",
            200,
            0,
            format!("Enabled rule: {name}\n"),
            "",
        ),
        (
            "disable",
            "PUT",
            200,
            0,
            format!("Disabled rule: {name}\n"),
            "",
        ),
        ("show", "GET", 404, 1, String::new(), missing.as_str()),
        ("enable", "PUT", 404, 1, String::new(), &missing),
        ("disable", "PUT", 403, 1, String::new(), &refusal),
    ] {
        let daemon = MockDaemon::start("operator").await;
        let reply = json!({"detail": raw("reason")});
        daemon.enqueue(method, "/api/rules/", status, reply);
        let stderr = stderr.to_owned();
        assert_eq!(
            run_in(&daemon, &[verb, &raw("rule")]).await,
            OperatorOutput {
                exit,
                stdout,
                stderr
            },
            "{verb} {status}"
        );
    }
}

#[tokio::test]
async fn usage_errors_escape_the_words_they_repeat() {
    let (word, option) = (raw("word"), raw("--option"));
    let (shown_word, shown_option) = (shown("word"), shown("--option"));
    let no_option = format!("No such option '{shown_option}'.");
    for (arguments, message) in [
        (
            &[word.as_str()][..],
            format!("No such command '{shown_word}'."),
        ),
        (&[&option], no_option.clone()),
        (&["list", &option], no_option),
        (
            &["show", "cli-v5a-rule", &word],
            format!("Got unexpected extra argument ({shown_word})"),
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        let output = run_in(&daemon, arguments).await;
        assert_eq!((output.exit, output.stdout.as_str()), (2, ""));
        let printed = output.stderr.split_once("\n\n").map(|(_, error)| error);
        assert_eq!(printed, Some(format!("Error: {message}\n").as_str()));
        assert!(daemon.requests().is_empty());
    }
}
