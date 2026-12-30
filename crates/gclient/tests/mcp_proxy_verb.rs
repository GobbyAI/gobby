use std::path::Path;

use serde_json::{json, Map, Value};
use tempfile::TempDir;

use super::run as run_verb;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};
use crate::mock_daemon::{MockDaemon, RequestRecord};

#[path = "mcp_proxy_discovery_verb.rs"]
mod discovery;
#[cfg(unix)]
#[path = "mcp_proxy_oauth_verb.rs"]
mod oauth;
#[path = "mcp_proxy_registry_verb.rs"]
mod registry;

const PROJECT: &str = "c5b00000-0000-4000-8000-000000000003";
const SERVER: &str = "cli-v5b-fixture";
const OUTSIDE: &str =
    "Error: not inside a registered Gobby project; pass --global for a machine-wide instance\n";

/// One queued daemon reply: method, path prefix, status and body.
type Reply = (&'static str, String, u16, Value);

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

/// A checkout whose marker names `id`.
fn marked(id: &str) -> TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir(directory.path().join(".gobby")).expect("marker dir");
    std::fs::write(
        directory.path().join(".gobby").join("project.json"),
        json!({"id": id, "name": "cli-v5b-project"}).to_string(),
    )
    .expect("marker");
    directory
}

fn unmarked() -> TempDir {
    tempfile::tempdir().expect("temp dir")
}

/// The daemon's answer that the marker's project is registered.
fn registered() -> Reply {
    (
        "GET",
        format!("/api/projects/{PROJECT}"),
        200,
        json!({"id": PROJECT, "name": "cli-v5b-project"}),
    )
}

fn healthy() -> Reply {
    (
        "GET",
        "/api/health".to_owned(),
        200,
        json!({"status": "ok"}),
    )
}

async fn run_with(
    arguments: &[String],
    cwd: &Path,
    replies: Vec<Reply>,
) -> (OperatorOutput, Vec<RequestRecord>) {
    let daemon = MockDaemon::start("operator").await;
    for (method, path, status, body) in replies {
        daemon.enqueue(method, &path, status, body);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run_verb(arguments, cwd, &client).await;
    let requests = daemon.requests();
    for request in &requests {
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
    }
    (output, requests)
}

async fn run_words(
    arguments: &[&str],
    cwd: &Path,
    replies: Vec<Reply>,
) -> (OperatorOutput, Vec<RequestRecord>) {
    run_with(&words(arguments), cwd, replies).await
}

fn targets(requests: &[RequestRecord]) -> Vec<String> {
    requests
        .iter()
        .map(|request| format!("{} {}", request.method, request.target))
        .collect()
}

fn golden_stdout(case_name: &str) -> String {
    CliGolden::load(case_name)
        .expect("recorded mcp-proxy case")
        .response
        .stdout
}

async fn replay(case_name: &str, cwd: &Path, replies: Vec<Reply>) -> Vec<RequestRecord> {
    let golden = CliGolden::load(case_name).expect("recorded mcp-proxy case");
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and arguments");
    assert_eq!(group, "mcp-proxy");
    let (output, requests) = run_with(arguments, cwd, replies).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    requests
}

fn failed(output: &OperatorOutput, exit: i32, stderr: &str) {
    assert_eq!(output.exit, exit, "exit status");
    assert_eq!(output.stdout, "", "stdout");
    assert_eq!(output.stderr, stderr, "stderr");
}

fn printed(output: &OperatorOutput, stdout: &str) {
    assert_eq!(output.exit, 0, "exit status");
    assert_eq!(output.stdout, stdout, "stdout");
    assert_eq!(output.stderr, "", "stderr");
}

fn usage(verb: &str, synopsis: &str, message: &str) -> String {
    format!(
        "Usage: gobby mcp-proxy {verb} {synopsis}\nTry 'gobby mcp-proxy {verb} --help' for \
         help.\n\nError: {message}\n"
    )
}

fn template() -> Value {
    json!({
        "name": "cli-v5b-template",
        "description": "Synthetic template.",
        "owner": "user",
        "scope": "project",
        "params": [{
            "name": "region", "required": false, "secret": false, "env": null,
            "arg_flag": null, "choices": ["north", "south"], "description": "Synthetic region."
        }]
    })
}

fn templates(scope: &str, items: Value) -> Vec<Reply> {
    let mut replies = Vec::new();
    if scope == "project" {
        replies.push(registered());
    }
    replies.push((
        "GET",
        "/api/mcp/templates".to_owned(),
        200,
        json!({"success": true, "templates": items}),
    ));
    replies
}

#[tokio::test]
async fn usage_cases_match_recorded_cli_without_a_request() {
    let checkout = marked(PROJECT);
    for case_name in [
        "cli_v5b_mcp_proxy_help",
        "cli_v5b_mcp_proxy_unknown_subcommand",
        "cli_v5b_mcp_proxy_list_servers_unknown_option",
        "cli_v5b_mcp_proxy_list_tools_unknown_option_case",
        "cli_v5b_mcp_proxy_get_schema_missing_tool",
        "cli_v5b_mcp_proxy_status_unknown_option",
    ] {
        let requests = replay(case_name, checkout.path(), Vec::new()).await;
        assert!(
            requests.is_empty(),
            "{case_name} sent {:?}",
            targets(&requests)
        );
    }
}

#[tokio::test]
async fn group_option_terminator_preserves_recorded_subcommand_usage() {
    let golden = CliGolden::load("cli_v5b_mcp_proxy_get_schema_missing_tool")
        .expect("recorded missing-tool case");
    let mut arguments = words(&["--"]);
    arguments.extend(golden.invocation.argv.iter().skip(1).cloned());
    let checkout = marked(PROJECT);
    let (output, requests) = run_with(&arguments, checkout.path(), Vec::new()).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(requests.is_empty());
}

#[tokio::test]
async fn call_tool_matches_recorded_output_with_the_short_option() {
    let case = "cli_v5b_mcp_proxy_call_tool";
    let golden = CliGolden::load(case).expect("recorded call-tool case");
    let result: Value = serde_json::from_str(&golden_stdout(case)).expect("recorded tool result");
    let checkout = marked(PROJECT);
    let (output, requests) = run_words(
        &["call-tool", SERVER, "echo", "-a", "text=cli-v5b"],
        checkout.path(),
        vec![
            healthy(),
            registered(),
            (
                "POST",
                "/api/mcp/tools/call".to_owned(),
                200,
                json!({"success": true, "result": result}),
            ),
        ],
    )
    .await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(
        targets(&requests),
        [
            "GET /api/health".to_owned(),
            format!("GET /api/projects/{PROJECT}"),
            "POST /api/mcp/tools/call".to_owned(),
        ]
    );
    assert_eq!(
        requests[2].body,
        Some(json!({
            "server_name": SERVER, "tool_name": "echo", "project_id": PROJECT,
            "arguments": {"text": "cli-v5b"},
        }))
    );
}

#[tokio::test]
async fn malformed_call_tool_argument_matches_the_recording_without_a_request() {
    let golden = CliGolden::load("cli_v5b_mcp_proxy_call_tool_bad_argument")
        .expect("recorded bad-argument case");
    let checkout = marked(PROJECT);
    let (output, requests) = run_words(
        &["call-tool", SERVER, "echo", "--arg=text"],
        checkout.path(),
        Vec::new(),
    )
    .await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(requests.is_empty());
}

#[tokio::test]
async fn call_tool_raw_disables_offloading_and_repeated_args_override_json() {
    let checkout = marked(PROJECT);
    let reply = json!({"success": true, "result": "echoed"});
    let (output, requests) = run_words(
        &[
            "call-tool",
            "-j{\"count\":1,\"keep\":null}",
            "--arg=count=2",
            "--arg",
            "enabled=true",
            "--raw",
            "--",
            SERVER,
            "echo",
        ],
        checkout.path(),
        vec![
            healthy(),
            registered(),
            ("POST", "/api/mcp/tools/call".to_owned(), 200, reply.clone()),
        ],
    )
    .await;
    let expected = serde_json::to_string_pretty(&reply).expect("raw reply JSON");
    printed(&output, &format!("{expected}\n"));
    assert_eq!(
        requests.last().and_then(|request| request.body.as_ref()),
        Some(&json!({
            "server_name": SERVER, "tool_name": "echo", "project_id": PROJECT,
            "offload": false, "arguments": {"count": 2, "keep": null, "enabled": true},
        }))
    );
}

#[tokio::test]
async fn call_tool_help_lists_the_python_short_options() {
    let checkout = unmarked();
    let (output, requests) = run_words(&["call-tool", "--help"], checkout.path(), vec![]).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert!(output.stdout.contains("-a, --arg TEXT"));
    assert!(output.stdout.contains("-j, --json-args TEXT"));
    assert!(requests.is_empty());
}

#[tokio::test]
async fn call_tool_invalid_json_does_not_contact_the_daemon() {
    let checkout = unmarked();
    for json in ["malformed\x1b", "[]", "null"] {
        let (output, requests) = run_words(
            &["call-tool", SERVER, "echo", "--json-args", json],
            checkout.path(),
            vec![],
        )
        .await;
        assert_eq!(output.exit, 1);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.starts_with("Error: Invalid JSON arguments:"));
        assert!(!output.stderr.contains('\x1b'));
        assert!(requests.is_empty());
    }
}

#[tokio::test]
async fn call_tool_failure_is_escaped_and_raw_preserves_the_reply() {
    let checkout = unmarked();
    let reply = json!({"success": false, "error": "refused\x1b\nsecond line"});
    for raw in [false, true] {
        let mut args = vec!["call-tool", SERVER, "echo"];
        if raw {
            args.push("--raw");
        }
        let (output, requests) = run_words(
            &args,
            checkout.path(),
            vec![
                healthy(),
                ("POST", "/api/mcp/tools/call".to_owned(), 200, reply.clone()),
            ],
        )
        .await;
        assert_eq!(requests.len(), 2);
        let body = requests[1].body.as_ref().expect("call payload");
        if raw {
            assert_eq!(body["offload"], false);
            assert_eq!(output.exit, 0);
            assert!(output.stderr.is_empty());
            assert_eq!(
                serde_json::from_str::<Value>(&output.stdout).expect("raw JSON"),
                reply
            );
        } else {
            assert!(body.get("offload").is_none());
            assert_eq!(output.exit, 1);
            assert!(output.stdout.is_empty());
            assert_eq!(output.stderr, "Error: refused\\u{1b}\\nsecond line\n");
        }
    }
}

#[tokio::test]
async fn call_tool_escapes_text_and_hides_a_server_error_body() {
    let checkout = unmarked();
    for (status, reply, expected_exit, expected_stdout, expected_stderr) in [
        (
            200,
            json!({"success": true, "result": "first\x1b\nsecond"}),
            0,
            "first\\u{1b}\nsecond\n",
            "",
        ),
        (
            500,
            json!({"detail": "private backend output"}),
            1,
            "",
            "Error: daemon returned HTTP 500\n",
        ),
    ] {
        let (output, requests) = run_words(
            &["call-tool", SERVER, "echo"],
            checkout.path(),
            vec![
                healthy(),
                ("POST", "/api/mcp/tools/call".to_owned(), status, reply),
            ],
        )
        .await;
        assert_eq!(output.exit, expected_exit);
        assert_eq!(output.stdout, expected_stdout);
        assert_eq!(output.stderr, expected_stderr);
        assert_eq!(requests.len(), 2);
    }
}

#[tokio::test]
async fn list_servers_matches_recorded_cli() {
    let stdout = golden_stdout("cli_v5b_mcp_proxy_list_servers");
    let servers: Vec<Value> = stdout
        .lines()
        .skip(2)
        .map(|line| {
            let fields: Vec<&str> = line.split("  ").collect();
            let [name, scope, template, state] = fields[..] else {
                panic!("server line {line:?}");
            };
            let mut row = Map::new();
            row.insert("name".to_owned(), json!(name));
            row.insert("state".to_owned(), json!(state));
            row.insert("connected".to_owned(), json!(state == "connected"));
            if !scope.is_empty() {
                // A configured row carries its scope and a null template.
                row.insert("scope".to_owned(), json!(scope));
                row.insert("template".to_owned(), Value::Null);
            }
            assert!(template.is_empty(), "recorded template column");
            Value::Object(row)
        })
        .collect();
    assert_eq!(servers.len(), 24);
    let reply = json!({"servers": servers, "templates": [], "total": 24, "connected": 22});
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_list_servers",
        checkout.path(),
        vec![
            registered(),
            ("GET", "/api/mcp/servers".to_owned(), 200, reply),
        ],
    )
    .await;
    assert_eq!(
        targets(&requests),
        [
            format!("GET /api/projects/{PROJECT}"),
            format!("GET /api/mcp/servers?project_id={PROJECT}"),
        ]
    );
}

#[tokio::test]
async fn list_tools_matches_recorded_cli() {
    let stdout = golden_stdout("cli_v5b_mcp_proxy_list_tools");
    let mut tools = Vec::new();
    let mut lines = stdout.lines().skip(2);
    while let Some(line) = lines.next() {
        let name = line.strip_prefix("  • ").expect("tool line");
        let brief = lines
            .next()
            .and_then(|line| line.strip_prefix("    "))
            .expect("brief line");
        let tool = if name == "echo" {
            // A tool without a brief prints its description.
            json!({"name": name, "description": brief})
        } else if brief.chars().count() == 60 {
            // The recorded brief was cut at 60 characters.
            json!({"name": name, "brief": format!("{brief}ders its result.")})
        } else {
            json!({"name": name, "brief": brief})
        };
        tools.push(tool);
    }
    assert_eq!(tools.len(), 8);
    let reply = json!({"success": true, "tools": {SERVER: tools}});
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_list_tools",
        checkout.path(),
        vec![
            registered(),
            ("GET", "/api/mcp/tools".to_owned(), 200, reply),
        ],
    )
    .await;
    assert_eq!(
        targets(&requests),
        [
            format!("GET /api/projects/{PROJECT}"),
            format!("GET /api/mcp/tools?server_filter={SERVER}&project_id={PROJECT}"),
        ]
    );
}

#[tokio::test]
async fn get_schema_cases_match_recorded_cli() {
    for (case_name, tool) in [
        ("cli_v5b_mcp_proxy_get_schema", "echo"),
        (
            "cli_v5b_mcp_proxy_get_schema_unknown_tool",
            "cli_v5b_absent_tool",
        ),
    ] {
        // The daemon answers an unknown tool with a 200 whose `success` is false.
        let reply: Value =
            serde_json::from_str(&golden_stdout(case_name)).expect("recorded schema reply");
        let checkout = marked(PROJECT);
        let requests = replay(
            case_name,
            checkout.path(),
            vec![
                registered(),
                ("POST", "/api/mcp/tools/schema".to_owned(), 200, reply),
            ],
        )
        .await;
        assert_eq!(
            targets(&requests),
            [
                format!("GET /api/projects/{PROJECT}"),
                "POST /api/mcp/tools/schema".to_owned(),
            ]
        );
        assert_eq!(
            requests[1].body,
            Some(json!({"server_name": SERVER, "tool_name": tool, "project_id": PROJECT}))
        );
    }
}

#[tokio::test]
async fn status_matches_recorded_cli_without_a_project_lookup() {
    let stdout = golden_stdout("cli_v5b_mcp_proxy_status");
    let (_, rows) = stdout
        .split_once("Server Health:\n")
        .expect("health section");
    let mut health = Map::new();
    for line in rows.lines() {
        let line: String = line.chars().skip(4).collect();
        let (name, rest) = line.split_once(": ").expect("health name");
        let (state, status) = rest
            .strip_suffix(')')
            .and_then(|rest| rest.split_once(" ("))
            .expect("health state");
        let mut info = Map::new();
        info.insert("state".to_owned(), json!(state));
        // A missing health reads as unknown.
        if status != "unknown" {
            info.insert("health".to_owned(), json!(status));
        }
        info.insert("failures".to_owned(), json!(0));
        health.insert(name.to_owned(), Value::Object(info));
    }
    let reply = json!({
        "total_servers": 24, "connected_servers": 22, "cached_tools": 343,
        "server_health": health
    });
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_status",
        checkout.path(),
        vec![("GET", "/api/mcp/status".to_owned(), 200, reply)],
    )
    .await;
    assert_eq!(targets(&requests), ["GET /api/mcp/status"]);
}

#[tokio::test]
async fn status_prints_failures_and_omits_an_empty_health_section() {
    let checkout = unmarked();
    let reply = json!({
        "total_servers": 1, "connected_servers": 0, "cached_tools": 0,
        "server_health": {SERVER: {"state": "failed", "health": "unhealthy", "failures": 3}}
    });
    let (output, _) = run_words(
        &["status"],
        checkout.path(),
        vec![("GET", "/api/mcp/status".to_owned(), 200, reply)],
    )
    .await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        "MCP Proxy Status:\n  Servers: 1\n  Connected: 0\n  Tools cached: 0\n\nServer \
         Health:\n  ○ cli-v5b-fixture: failed (unhealthy) - 3 failures\n",
    );
    let (output, _) = run_words(
        &["status"],
        checkout.path(),
        vec![("GET", "/api/mcp/status".to_owned(), 200, json!({}))],
    )
    .await;
    printed(
        &output,
        "MCP Proxy Status:\n  Servers: 0\n  Connected: 0\n  Tools cached: 0\n",
    );
}

#[tokio::test]
async fn template_cases_match_recorded_cli() {
    let checkout = marked(PROJECT);
    for case_name in [
        "cli_v5b_mcp_proxy_list_templates",
        "cli_v5b_mcp_proxy_show_template",
        "cli_v5b_mcp_proxy_show_template_unknown",
    ] {
        let requests = replay(
            case_name,
            checkout.path(),
            templates("project", json!([template()])),
        )
        .await;
        assert_eq!(
            targets(&requests),
            [
                format!("GET /api/projects/{PROJECT}"),
                format!("GET /api/mcp/templates?scope=project&project_id={PROJECT}"),
            ],
            "{case_name}"
        );
    }
    let outside = unmarked();
    let requests = replay(
        "cli_v5b_mcp_proxy_list_templates_outside_project",
        outside.path(),
        Vec::new(),
    )
    .await;
    assert!(requests.is_empty(), "sent {:?}", targets(&requests));
}

#[tokio::test]
async fn global_templates_skip_the_project() {
    let checkout = marked(PROJECT);
    let (output, requests) = run_words(
        &["list-templates", "--global"],
        checkout.path(),
        templates("global", json!([template()])),
    )
    .await;
    printed(&output, "cli-v5b-template  project  user\n");
    assert_eq!(targets(&requests), ["GET /api/mcp/templates?scope=global"]);

    let (output, requests) = run_words(
        &["show-template", "--global", "cli-v5b-template"],
        checkout.path(),
        templates("global", json!([template()])),
    )
    .await;
    assert_eq!(output.exit, 0);
    assert!(output.stdout.ends_with("}\nregion\n"), "{}", output.stdout);
    assert_eq!(targets(&requests), ["GET /api/mcp/templates?scope=global"]);
}

#[tokio::test]
async fn an_unregistered_or_invalid_marker_is_no_project() {
    let checkout = marked(PROJECT);
    let missing = (
        "GET",
        format!("/api/projects/{PROJECT}"),
        404,
        json!({"detail": "Project not found"}),
    );
    let (output, requests) = run_words(
        &["list-servers"],
        checkout.path(),
        vec![
            missing.clone(),
            (
                "GET",
                "/api/mcp/servers".to_owned(),
                200,
                json!({"servers": []}),
            ),
        ],
    )
    .await;
    printed(&output, "No MCP servers configured.\n");
    assert_eq!(
        targets(&requests),
        [
            format!("GET /api/projects/{PROJECT}"),
            "GET /api/mcp/servers".to_owned(),
        ]
    );

    let (output, requests) = run_words(&["list-templates"], checkout.path(), vec![missing]).await;
    failed(&output, 1, OUTSIDE);
    assert_eq!(targets(&requests), [format!("GET /api/projects/{PROJECT}")]);

    let invalid = marked("not-a-project-id");
    let (output, requests) = run_words(
        &["list-tools"],
        invalid.path(),
        vec![(
            "GET",
            "/api/mcp/tools".to_owned(),
            200,
            json!({"tools": {}}),
        )],
    )
    .await;
    printed(&output, "No tools available.\n");
    assert_eq!(targets(&requests), ["GET /api/mcp/tools"]);
}

#[tokio::test]
async fn a_code_index_root_does_not_hide_the_project_marker() {
    // Python walks up to the nearest `.gobby/project.json` and ignores `gcode.json`.
    let checkout = marked(PROJECT);
    let nested = checkout.path().join("nested");
    std::fs::create_dir_all(nested.join(".gobby")).expect("nested marker dir");
    std::fs::write(
        nested.join(".gobby").join("gcode.json"),
        json!({"project_id": "c5b00000-0000-4000-8000-000000000009"}).to_string(),
    )
    .expect("code index marker");
    let (output, requests) = run_words(
        &["list-servers"],
        &nested,
        vec![
            registered(),
            (
                "GET",
                "/api/mcp/servers".to_owned(),
                200,
                json!({"servers": []}),
            ),
        ],
    )
    .await;
    printed(&output, "No MCP servers configured.\n");
    assert_eq!(
        targets(&requests),
        [
            format!("GET /api/projects/{PROJECT}"),
            format!("GET /api/mcp/servers?project_id={PROJECT}"),
        ]
    );
}

#[tokio::test]
async fn a_marker_id_is_sent_in_canonical_form() {
    let checkout = marked(&PROJECT.to_uppercase());
    let (output, requests) = run_words(
        &["list-servers"],
        checkout.path(),
        vec![
            registered(),
            (
                "GET",
                "/api/mcp/servers".to_owned(),
                200,
                json!({"servers": []}),
            ),
        ],
    )
    .await;
    printed(&output, "No MCP servers configured.\n");
    assert_eq!(
        targets(&requests),
        [
            format!("GET /api/projects/{PROJECT}"),
            format!("GET /api/mcp/servers?project_id={PROJECT}"),
        ]
    );
}

#[tokio::test]
async fn refused_replies_exit_one_and_hide_server_error_bodies() {
    let checkout = unmarked();
    for (status, stderr) in [
        (500, "Error: daemon returned HTTP 500\n"),
        (503, "Error: daemon backend unavailable (HTTP 503)\n"),
    ] {
        let (output, _) = run_words(
            &["status"],
            checkout.path(),
            vec![(
                "GET",
                "/api/mcp/status".to_owned(),
                status,
                json!({"detail": "synthetic backend output"}),
            )],
        )
        .await;
        failed(&output, 1, stderr);
    }

    let refusal = json!({"detail": "Server 'cli-v5b-absent' not found"});
    let (output, _) = run_words(
        &["get-schema", "cli-v5b-absent", "echo"],
        checkout.path(),
        vec![(
            "POST",
            "/api/mcp/tools/schema".to_owned(),
            404,
            refusal.clone(),
        )],
    )
    .await;
    failed(&output, 1, &format!("Error: {refusal}\n"));

    let project = marked(PROJECT);
    let (output, requests) = run_words(
        &["list-servers"],
        project.path(),
        vec![(
            "GET",
            format!("/api/projects/{PROJECT}"),
            500,
            json!({"detail": "synthetic backend output"}),
        )],
    )
    .await;
    failed(&output, 1, "Error: daemon returned HTTP 500\n");
    assert_eq!(targets(&requests), [format!("GET /api/projects/{PROJECT}")]);
}

#[tokio::test]
async fn an_unreachable_daemon_exits_three() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    let client =
        OperatorClient::new(&format!("http://{address}"), Some("operator")).expect("client");
    let checkout = unmarked();
    let output = run_verb(&words(&["status"]), checkout.path(), &client).await;
    assert_eq!(output.exit, 3);
    assert_eq!(output.stderr, "Error: daemon request failed\n");
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn output_escapes_untrusted_text() {
    let checkout = unmarked();
    let servers = json!({
        "servers": [{"name": "evil\u{1b}[31m", "scope": "global", "state": "connected"}],
        "total": 1, "connected": 1
    });
    let (output, _) = run_words(
        &["list-servers"],
        checkout.path(),
        vec![("GET", "/api/mcp/servers".to_owned(), 200, servers.clone())],
    )
    .await;
    printed(
        &output,
        "MCP Servers (1/1 connected):\nNAME  SCOPE  TEMPLATE  STATE\nevil\\u{1b}[31m  global    \
         connected\n",
    );

    let (output, _) = run_words(
        &["list-servers", "--json"],
        checkout.path(),
        vec![(
            "GET",
            "/api/mcp/servers".to_owned(),
            200,
            json!({"servers": [{"name": "café\u{1b}"}]}),
        )],
    )
    .await;
    printed(
        &output,
        "{\n  \"servers\": [\n    {\n      \"name\": \"caf\\u00e9\\u001b\"\n    }\n  ]\n}\n",
    );

    let long = "é".repeat(70);
    let tools = json!({"tools": {SERVER: [
        {"name": "wide", "brief": long},
        {"name": "bell\u{7}", "description": "rings\u{7}"},
        {"name": "quiet", "brief": ""}
    ]}});
    let (output, _) = run_words(
        &["list-tools"],
        checkout.path(),
        vec![("GET", "/api/mcp/tools".to_owned(), 200, tools)],
    )
    .await;
    printed(
        &output,
        &format!(
            "\ncli-v5b-fixture:\n  • wide\n    {}\n  • bell\\u{{7}}\n    rings\\u{{7}}\n  • \
             quiet\n",
            "é".repeat(60)
        ),
    );

    let mut hostile = template();
    hostile["params"][0]["name"] = json!("region\u{1b}]0;x");
    let (output, _) = run_words(
        &["show-template", "--global", "cli-v5b-template"],
        checkout.path(),
        templates("global", json!([hostile])),
    )
    .await;
    assert_eq!(output.exit, 0);
    assert!(
        output.stdout.ends_with("}\nregion\\u{1b}]0;x\n"),
        "{}",
        output.stdout
    );
    assert!(!output.stdout.contains('\u{1b}'));
}

#[tokio::test]
async fn empty_replies_print_python_notices() {
    let checkout = unmarked();
    let (output, _) = run_words(
        &["list-tools", "--server", SERVER],
        checkout.path(),
        vec![(
            "GET",
            "/api/mcp/tools".to_owned(),
            200,
            json!({"tools": {SERVER: []}}),
        )],
    )
    .await;
    assert_eq!(output.stdout, "\ncli-v5b-fixture:\n  (no tools)\n");
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());

    let (output, _) = run_words(
        &["list-templates", "--global"],
        checkout.path(),
        templates("global", json!([])),
    )
    .await;
    printed(&output, "No MCP templates visible.\n");

    let (output, _) = run_words(
        &["status", "--json"],
        checkout.path(),
        vec![(
            "GET",
            "/api/mcp/status".to_owned(),
            200,
            json!({"total_servers": 0}),
        )],
    )
    .await;
    printed(&output, "{\n  \"total_servers\": 0\n}\n");
}

#[tokio::test]
async fn options_follow_click() {
    let checkout = unmarked();
    for arguments in [
        &["list-tools", "--server=cli-v5b-fixture"][..],
        &["list-tools", "-s", "cli-v5b-fixture"],
        &[
            "list-tools",
            "--server",
            "other",
            "--server",
            "cli-v5b-fixture",
        ],
    ] {
        let (output, requests) = run_words(
            arguments,
            checkout.path(),
            vec![(
                "GET",
                "/api/mcp/tools".to_owned(),
                200,
                json!({"tools": {}}),
            )],
        )
        .await;
        printed(&output, "No tools available.\n");
        assert_eq!(
            targets(&requests),
            [format!("GET /api/mcp/tools?server_filter={SERVER}")],
            "{arguments:?}"
        );
    }

    let refused: [(&[&str], i32, String); 7] = [
        (
            &["list-tools", "--server"],
            2,
            "Error: Option '--server' requires an argument.\n".to_owned(),
        ),
        (
            &["list-servers", "--json=yes"],
            2,
            "Error: Option '--json' does not take a value.\n".to_owned(),
        ),
        (
            &["status", "extra"],
            2,
            usage(
                "status",
                "[OPTIONS]",
                "Got unexpected extra argument (extra)",
            ),
        ),
        (
            &["get-schema", SERVER, "echo", "more"],
            2,
            usage(
                "get-schema",
                "[OPTIONS] SERVER_NAME TOOL_NAME",
                "Got unexpected extra argument (more)",
            ),
        ),
        (
            &["get-schema"],
            2,
            usage(
                "get-schema",
                "[OPTIONS] SERVER_NAME TOOL_NAME",
                "Missing argument 'SERVER_NAME'.",
            ),
        ),
        (
            &["show-template"],
            2,
            usage(
                "show-template",
                "[OPTIONS] NAME",
                "Missing argument 'NAME'.",
            ),
        ),
        (
            &["list-templates", "--no-such-option"],
            2,
            usage(
                "list-templates",
                "[OPTIONS]",
                "No such option '--no-such-option'.",
            ),
        ),
    ];
    let marked_checkout = marked(PROJECT);
    for (arguments, exit, stderr) in refused {
        let (output, requests) = run_words(arguments, marked_checkout.path(), Vec::new()).await;
        failed(&output, exit, &stderr);
        assert!(
            requests.is_empty(),
            "{arguments:?} sent {:?}",
            targets(&requests)
        );
    }

    let (output, requests) = run_words(&[], marked_checkout.path(), Vec::new()).await;
    let help = golden_stdout("cli_v5b_mcp_proxy_help");
    assert_eq!(output.exit, 2);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, help);
    assert!(requests.is_empty());
}

#[tokio::test]
async fn subcommand_help_matches_click() {
    // Rendered by the Python CLI at 80 columns. get-schema drops Python's examples paragraph,
    // which names third-party servers.
    let cases = [
        (
            "list-servers",
            concat!(
                "Usage: gobby mcp-proxy list-servers [OPTIONS]\n\n",
                "  List all configured MCP servers.\n\n",
                "Options:\n",
                "  --json  Output as JSON\n",
                "  --help  Show this message and exit.\n",
            ),
        ),
        (
            "list-tools",
            concat!(
                "Usage: gobby mcp-proxy list-tools [OPTIONS]\n\n",
                "  List tools from MCP servers.\n\n",
                "Options:\n",
                "  -s, --server TEXT  Filter by server name\n",
                "  --json             Output as JSON\n",
                "  --help             Show this message and exit.\n",
            ),
        ),
        (
            "get-schema",
            concat!(
                "Usage: gobby mcp-proxy get-schema [OPTIONS] SERVER_NAME TOOL_NAME\n\n",
                "  Get full schema for a specific tool.\n\n",
                "Options:\n",
                "  --help  Show this message and exit.\n",
            ),
        ),
        (
            "status",
            concat!(
                "Usage: gobby mcp-proxy status [OPTIONS]\n\n",
                "  Show MCP proxy status and health.\n\n",
                "Options:\n",
                "  --json  Output as JSON\n",
                "  --help  Show this message and exit.\n",
            ),
        ),
        (
            "list-templates",
            concat!(
                "Usage: gobby mcp-proxy list-templates [OPTIONS]\n\n",
                "  List MCP server templates visible to this project.\n\n",
                "Options:\n",
                "  --global  List global templates\n",
                "  --json    Output as JSON\n",
                "  --help    Show this message and exit.\n",
            ),
        ),
        (
            "show-template",
            concat!(
                "Usage: gobby mcp-proxy show-template [OPTIONS] NAME\n\n",
                "  Print one template's parameter contract.\n\n",
                "Options:\n",
                "  --global  Look up a global template\n",
                "  --help    Show this message and exit.\n",
            ),
        ),
    ];
    let checkout = marked(PROJECT);
    for (verb, help) in cases {
        let (output, requests) = run_words(&[verb, "--help"], checkout.path(), Vec::new()).await;
        printed(&output, help);
        assert!(requests.is_empty(), "{verb} sent {:?}", targets(&requests));
    }
}
