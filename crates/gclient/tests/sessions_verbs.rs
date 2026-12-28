#[path = "support/cli_golden.rs"]
pub(super) mod cli_golden;

use std::collections::BTreeMap;

use super::mock_daemon::MockDaemon;
use cli_golden::CliGolden;
use gobby_client::command::{
    operator::{OperatorClient, OperatorOutput},
    sessions,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const LIST_PATH: &str = "/api/sessions";
const SHOW_PATH: &str = "/api/mcp/gobby-sessions/tools/get_session";
const MESSAGES_PATH: &str = "/api/sessions/a3110000-0000-4000-8000-000000000001/messages";
const ATTENTION_PATH: &str = "/api/attention/roster";
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const PROJECT_PATH: &str = "/api/projects/00000000-0000-0000-0000-000000000e2e";
const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const MACHINE: &str = "eceac6f2-5a13-4b0e-992c-ff7a2d39fcc7";
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const ACTIVE: &str = "2026-01-01T01:00:00+00:00";
const MASKS: [(&str, &str); 5] = [
    (MACHINE, "@uuid:1@"),
    (PROJECT, "@uuid:2@"),
    (SESSION, "@uuid:3@"),
    (CREATED, "@ts:1@"),
    (ACTIVE, "@ts:2@"),
];

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

fn golden(name: &str) -> CliGolden {
    let case = CliGolden::load(name).expect("recorded sessions command");
    assert!(case.invocation.cwd.is_none());
    assert_eq!(case.invocation.stdin.as_deref(), Some(""));
    assert_eq!(case.invocation.argv[0], "sessions");
    case
}

fn session() -> Value {
    let case = golden("cli_v3_sessions_show_seeded");
    let fixture = MASKS
        .iter()
        .fold(case.response.stdout, |text, (value, mask)| {
            text.replace(*mask, value)
        });
    serde_json::from_str(&fixture).expect("recorded session row")
}

async fn replay(case: &CliGolden, daemon: &MockDaemon) {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = sessions::run(&case.invocation.argv[1..], cwd.path(), &client).await;
    let stdout = MASKS.iter().fold(output.stdout, |text, (value, mask)| {
        text.replace(*value, mask)
    });
    case.assert_output(output.exit, &stdout, &output.stderr);
}

#[tokio::test]
async fn list_seeded_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_list_seeded");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", PROJECT_PATH, 200, json!({"id": PROJECT}));
    let mut row = session();
    row["project_name"] = json!("E2E Test Project");
    row["worktree_id"] = Value::Null;
    row["stored_parent_session_id"] = Value::Null;
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [row], "count": 1, "next_cursor": null}),
    );
    replay(&case, &daemon).await;
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, PROJECT_PATH);
    let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), requests[1].target))
        .expect("recorded request URL");
    assert_eq!(target.path(), LIST_PATH);
    let query: std::collections::BTreeMap<_, _> = target.query_pairs().collect();
    assert_eq!(query.get("project_id").map(AsRef::as_ref), Some(PROJECT));
    assert_eq!(query.get("limit").map(AsRef::as_ref), Some("20"));
}

#[tokio::test]
async fn list_json_uses_stored_parent_and_omits_transport_field() {
    let daemon = MockDaemon::start("operator").await;
    let direct = "a3120000-0000-4000-8000-000000000002";
    let live = "a3130000-0000-4000-8000-000000000003";
    let mut child = session();
    child["parent_session_id"] = json!(live);
    child["stored_parent_session_id"] = json!(direct);
    let mut root = session();
    root["id"] = json!(live);
    root["stored_parent_session_id"] = Value::Null;
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [child, root], "count": 2, "next_cursor": null}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = sessions::run(&["list".into(), "--json".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let rows: Vec<Value> = serde_json::from_str(&output.stdout).expect("sessions JSON");
    assert_eq!(rows[0]["parent_session_id"], direct);
    assert_eq!(rows[1].get("parent_session_id"), Some(&Value::Null));
    assert!(rows
        .iter()
        .all(|row| row.get("stored_parent_session_id").is_none()));
}

#[tokio::test]
async fn list_unknown_option_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_list_unknown_option");
    let daemon = MockDaemon::start("operator").await;
    replay(&case, &daemon).await;
    assert!(daemon.requests().is_empty(), "usage error sent no request");
}

#[tokio::test]
async fn list_rejects_unresolved_project_before_listing() {
    for (reference, path, status, response) in [
        (
            PROJECT,
            PROJECT_PATH,
            404,
            json!({"detail": "Project not found"}),
        ),
        ("unknown", "/api/projects", 200, json!([])),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue("GET", path, status, response);
        let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
        let cwd = project_dir();
        let args = ["list", "--project", reference, "--json"].map(str::to_owned);
        let output = sessions::run(&args, cwd.path(), &client).await;
        assert_eq!(output.exit, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("Project not found: {reference}\n"));
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, path);
    }
}

#[tokio::test]
async fn list_and_stats_print_only_the_status_of_a_list_server_error() {
    for verb in ["list", "stats"] {
        for status in [500, 504] {
            let daemon = MockDaemon::start("operator").await;
            daemon.enqueue("GET", LIST_PATH, status, json!({"detail": "server detail"}));
            let client =
                OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
            let cwd = project_dir();
            let output = sessions::run(&[verb.to_owned()], cwd.path(), &client).await;
            assert_eq!(
                (output.exit, output.stdout.as_str(), output.stderr),
                (1, "", format!("daemon returned HTTP {status}\n")),
                "{verb} {status}"
            );
            assert_eq!(daemon.requests().len(), 1, "{verb} {status}");
        }
    }
}

async fn show_replay(name: &str, result: Value) -> usize {
    let case = golden(name);
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SHOW_PATH,
        200,
        json!({"success": true, "result": result}),
    );
    replay(&case, &daemon).await;
    let requests = daemon.requests();
    let request = requests.first().expect("session show request");
    assert_eq!(request.target, SHOW_PATH);
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.body,
        Some(json!({"session_id": case.invocation.argv[2]}))
    );
    requests.len()
}

#[tokio::test]
async fn show_seeded_matches_recorded_cli() {
    let mut row = session();
    row["found"] = json!(true);
    let requests = show_replay("cli_v3_sessions_show_seeded", row).await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn show_unknown_matches_recorded_cli() {
    let requests = show_replay(
        "cli_v3_sessions_show_unknown",
        json!({"found": false, "error": "Session not found"}),
    )
    .await;
    assert_eq!(requests, 1);
}

fn enqueue_message_session(daemon: &MockDaemon, found: bool) {
    let result = if found {
        json!({"found": true, "id": SESSION})
    } else {
        json!({"found": false, "error": "Session not found"})
    };
    daemon.enqueue(
        "POST",
        SHOW_PATH,
        200,
        json!({"success": true, "result": result}),
    );
}

fn assert_message_window(daemon: &MockDaemon, reference: &str, query: &[(&str, &str)]) {
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, SHOW_PATH);
    assert_eq!(requests[0].body, Some(json!({"session_id": reference})));
    assert_eq!(requests[1].method, "GET");
    let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), requests[1].target))
        .expect("recorded request URL");
    let actual: BTreeMap<_, _> = target.query_pairs().into_owned().collect();
    let expected: BTreeMap<_, _> = query
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    assert_eq!(target.path(), MESSAGES_PATH);
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn messages_seeded_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_messages_seeded");
    let daemon = MockDaemon::start("operator").await;
    enqueue_message_session(&daemon, true);
    daemon.enqueue(
        "GET",
        MESSAGES_PATH,
        200,
        json!({"status": "success", "format": "flat", "messages": [], "total_count": 0}),
    );
    replay(&case, &daemon).await;
    assert_eq!(daemon.http_request_count(), 2);
    assert_message_window(
        &daemon,
        SESSION,
        &[("flat", "true"), ("limit", "50"), ("offset", "0")],
    );
}

#[tokio::test]
async fn messages_unknown_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_messages_unknown");
    let daemon = MockDaemon::start("operator").await;
    enqueue_message_session(&daemon, false);
    replay(&case, &daemon).await;
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, SHOW_PATH);
    assert_eq!(
        requests[0].body,
        Some(json!({"session_id": case.invocation.argv[2]}))
    );
}

#[tokio::test]
async fn messages_sends_click_window_options_and_prints_the_tool_name() {
    let daemon = MockDaemon::start("operator").await;
    enqueue_message_session(&daemon, true);
    daemon.enqueue(
        "GET",
        MESSAGES_PATH,
        200,
        json!({"status": "success", "format": "flat", "total_count": 7,
               "messages": [{"role": "tool", "message_index": 3,
                             "tool_name": "fixture-tool", "content": "not printed"}]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = ["messages", "#17", "-n1", "-o2", "-rtool"].map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(output.stderr, "");
    assert_eq!(
        output.stdout,
        "Messages for session a3110000-000 (1/7):\n\n🔧 [3] tool: fixture-tool\n"
    );
    assert_message_window(
        &daemon,
        "#17",
        &[
            ("flat", "true"),
            ("limit", "1"),
            ("offset", "2"),
            ("role", "tool"),
        ],
    );
}

#[tokio::test]
async fn list_text_applies_filters_and_shows_only_blocked_attention() {
    let daemon = MockDaemon::start("operator").await;
    let mut row = session();
    row["usage_input_tokens"] = json!(1250);
    let mut other = session();
    let other_id = "a3120000-0000-4000-8000-000000000002";
    other["id"] = json!(other_id);
    other["ref"] = json!("E2E Test Project#32");
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [row, other], "count": 2}),
    );
    daemon.enqueue(
        "GET",
        ATTENTION_PATH,
        200,
        json!({"blocked_reasons_by_session": {(SESSION): ["Approval"]}, "entries": [
            {"session_id": SESSION, "attention": {"state": "blocked", "reason": "Approval"}},
            {"session_id": other_id, "attention": null, "provider_error": {
                "error_type": "provider_error", "message": "Provider failed",
                "attempts": 1, "retryable": false, "generation": 1
            }}
        ]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = [
        "list",
        "-n",
        "2",
        "-s",
        "completed",
        "--source",
        "codex",
        "--machine-id",
        MACHINE,
    ]
    .map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Found 2 sessions:\n\n✓ E2E Test Project#31 a3110000  {:<12} {:<28} 1.2K\n✓ E2E Test Project#32 a3120000  {:<12} {:<28} \n",
            "codex", "! Approval", "codex", ""
        ),
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), requests[0].target))
        .expect("recorded request URL");
    let query: std::collections::BTreeMap<_, _> = target.query_pairs().collect();
    assert_eq!(query.get("limit").map(AsRef::as_ref), Some("2"));
    assert_eq!(query.get("status").map(AsRef::as_ref), Some("completed"));
    assert_eq!(query.get("source").map(AsRef::as_ref), Some("codex"));
    assert_eq!(query.get("machine_id").map(AsRef::as_ref), Some(MACHINE));
    assert!(!query.contains_key("project_id"), "no implicit list filter");
    assert_eq!(requests[1].target, ATTENTION_PATH);
}

#[tokio::test]
async fn list_text_shows_all_snapshot_reasons_even_without_roster_entries() {
    let daemon = MockDaemon::start("operator").await;
    let mut other = session();
    let other_id = "a3120000-0000-4000-8000-000000000002";
    other["id"] = json!(other_id);
    other["ref"] = json!("E2E Test Project#32");
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [session(), other], "count": 2}),
    );
    daemon.enqueue(
        "GET",
        ATTENTION_PATH,
        200,
        json!({
            "entries": [
                {"session_id": SESSION, "attention": {"state": "blocked", "reason": "Review"}},
            ],
            "blocked_reasons_by_session": {
                (SESSION): ["Approval", "Review"],
                (other_id): ["Attention required"],
            },
        }),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = sessions::run(&["list".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Found 2 sessions:\n\n✓ E2E Test Project#31 a3110000  {:<12} {:<28} \n✓ E2E Test Project#32 a3120000  {:<12} {:<28} \n",
            "codex", "!2 Approval; Review", "codex", "! Attention required"
        ),
    );
}

#[tokio::test]
async fn show_delegates_short_reference_and_renders_text() {
    let daemon = MockDaemon::start("operator").await;
    let mut row = session();
    row["found"] = json!(true);
    row["git_branch"] = json!("feature/session");
    daemon.enqueue(
        "POST",
        SHOW_PATH,
        200,
        json!({"success": true, "result": row}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = sessions::run(&["show".into(), "#31".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("Session: {SESSION}\nStatus: completed\nSource: codex\nProject: {PROJECT}\nBranch: feature/session\nCreated: {CREATED}\nUpdated: {CREATED}\n"),
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, SHOW_PATH);
    assert_eq!(requests[0].body, Some(json!({"session_id": "#31"})));
}

#[tokio::test]
async fn list_escapes_terminal_references_and_attention_reasons() {
    let daemon = MockDaemon::start("operator").await;
    let mut row = session();
    row["ref"] = json!("Test\nProject#31");
    row["source"] = json!("agent\tname");
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [row], "count": 1}),
    );
    daemon.enqueue(
        "GET",
        ATTENTION_PATH,
        200,
        json!({"blocked_reasons_by_session": {(SESSION): ["Review\rrequired"]}, "entries": [
            {"session_id": SESSION, "attention": {"state": "blocked", "reason": "Review\rrequired"}}
        ]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = sessions::run(&["list".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Found 1 sessions:\n\n✓ Test\\nProject#31 a3110000  {:<12} {:<28} \n",
            r"agent\tname", r"! Review\rrequired"
        )
    );
}

#[tokio::test]
async fn show_escapes_terminal_branch_and_summary_and_keeps_json_values() {
    let daemon = MockDaemon::start("operator").await;
    let branch = "feature\u{1b}/résumé";
    let summary = "One line\nSecond\u{85} line";
    let mut row = session();
    row["found"] = json!(true);
    row["git_branch"] = json!(branch);
    row["summary_markdown"] = json!(summary);
    for _ in 0..2 {
        daemon.enqueue(
            "POST",
            SHOW_PATH,
            200,
            json!({"success": true, "result": &row}),
        );
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = ["show", "--json", "#31"].map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let decoded: Value = serde_json::from_str(&output.stdout).expect("session JSON");
    assert_eq!(decoded["git_branch"], branch);
    assert_eq!(decoded["summary_markdown"], summary);

    let args = ["show", "#31"].map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Session: {SESSION}\nStatus: completed\nSource: codex\nProject: {PROJECT}\nBranch: feature\\u{{1b}}/résumé\nCreated: {CREATED}\nUpdated: {CREATED}\n\nSummary:\nOne line\nSecond\\u{{85}} line\n"
        )
    );
}

async fn stats(args: &[&str], daemon: &MockDaemon) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args: Vec<String> = std::iter::once("stats")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    sessions::run(&args, cwd.path(), &client).await
}

/// The decoded query of every recorded request, all of which must list sessions.
fn list_queries(daemon: &MockDaemon) -> Vec<BTreeMap<String, String>> {
    daemon
        .requests()
        .iter()
        .map(|request| {
            let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), request.target))
                .expect("recorded request URL");
            assert_eq!(target.path(), LIST_PATH);
            target.query_pairs().into_owned().collect()
        })
        .collect()
}

#[tokio::test]
async fn stats_seeded_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_stats_seeded");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", PROJECT_PATH, 200, json!({"id": PROJECT}));
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [session()], "count": 1, "next_cursor": null}),
    );
    replay(&case, &daemon).await;
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, PROJECT_PATH);
    let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), requests[1].target))
        .expect("recorded request URL");
    assert_eq!(target.path(), LIST_PATH);
    assert!(target
        .query_pairs()
        .any(|(name, value)| name == "project_id" && value == PROJECT));
}

#[tokio::test]
async fn stats_unknown_option_matches_recorded_cli() {
    let case = golden("cli_v3_sessions_stats_unknown_option");
    let daemon = MockDaemon::start("operator").await;
    replay(&case, &daemon).await;
    assert!(daemon.requests().is_empty(), "usage error sent no request");
}

#[tokio::test]
async fn stats_help_names_the_project_option_and_the_group_lists_stats() {
    let daemon = MockDaemon::start("operator").await;
    let output = stats(&["--help"], &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        "Usage: gobby sessions stats [OPTIONS]\n\n  Show session statistics.\n\nOptions:\n  -p, --project TEXT  Filter by project (name or UUID)\n  --help              Show this message and exit.\n"
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let group = sessions::run(&["--help".into()], cwd.path(), &client).await;
    assert!(
        group
            .stdout
            .contains("\n  stats                Show session statistics.\n"),
        "{}",
        group.stdout
    );
    assert!(daemon.requests().is_empty(), "help sent no request");
}

#[tokio::test]
async fn stats_without_sessions_prints_the_empty_message() {
    // An empty project reference is no filter, so it is never looked up.
    for args in [&[][..], &["--project", ""][..]] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue(
            "GET",
            LIST_PATH,
            200,
            json!({"sessions": [], "count": 0, "next_cursor": null}),
        );
        let output = stats(args, &daemon).await;
        assert_eq!(output.exit, 0, "{}", output.stderr);
        assert_eq!(output.stdout, "No sessions found.\n");
        let queries = list_queries(&daemon);
        assert_eq!(queries.len(), 1);
        assert!(!queries[0].contains_key("project_id"));
    }
}

#[tokio::test]
async fn stats_sorts_counts_and_keeps_unrecognized_names() {
    let daemon = MockDaemon::start("operator").await;
    let rows: Vec<Value> = [
        ("expired", "synthetic-cli"),
        ("active", "grok"),
        ("expired", "claude"),
        ("paused\tlate", "synthetic-cli"),
    ]
    .iter()
    .map(|(status, source)| json!({"status": status, "source": source}))
    .collect();
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": rows, "count": 4, "next_cursor": null}),
    );
    let output = stats(&[], &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        "Session Statistics:\n  Total Sessions: 4\n\n  By Status:\n    active: 1\n    expired: 2\n    paused\\tlate: 1\n\n  By Source:\n    claude: 1\n    grok: 1\n    synthetic-cli: 2\n"
    );
}

#[tokio::test]
async fn stats_rejects_unresolved_project_before_listing() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", "/api/projects", 200, json!([]));
    let output = stats(&["-p", "unknown"], &daemon).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, "Project not found: unknown\n");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/api/projects");
}

/// The project and usage errors that stats shares with list escape caller text.
#[tokio::test]
async fn list_escapes_caller_text_in_errors() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", "/api/projects", 200, json!([]));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = ["list", "-p", "bad\nname"].map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stderr, "Project not found: bad\\nname\n");

    let args = ["list", "--bad\u{1b}[2J"].map(str::to_owned);
    let output = sessions::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 2);
    assert!(!output.stderr.contains('\u{1b}'), "{}", output.stderr);
    assert!(
        output
            .stderr
            .ends_with("Error: No such option '--bad\\u{1b}[2J'.\n"),
        "{}",
        output.stderr
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1, "only the project lookup was sent");
}

#[tokio::test]
async fn stats_stops_at_ten_thousand_sessions() {
    let daemon = MockDaemon::start("operator").await;
    // Every page, the tenth included, offers a next page; an eleventh must stay unread.
    for page in 0..11 {
        let mut rows = vec![json!({"status": "expired", "source": "claude"}); 1000];
        if page == 9 {
            rows[999] = json!({"status": "active", "source": "grok"});
        }
        daemon.enqueue(
            "GET",
            LIST_PATH,
            200,
            json!({"sessions": rows, "count": 1000, "next_cursor": {
                "updated_at": CREATED, "id": format!("cursor-{page}")
            }}),
        );
    }
    let output = stats(&[], &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        "Session Statistics:\n  Total Sessions: 10000\n\n  By Status:\n    active: 1\n    expired: 9999\n\n  By Source:\n    claude: 9999\n    grok: 1\n"
    );
    let cursors: Vec<_> = list_queries(&daemon)
        .iter_mut()
        .map(|query| query.remove("cursor_id"))
        .collect();
    let expected: Vec<_> = std::iter::once(None)
        .chain((0..9).map(|page| Some(format!("cursor-{page}"))))
        .collect();
    assert_eq!(cursors, expected);
}

/// Click reports an option missing its value with the error line alone, without usage.
#[tokio::test]
async fn option_missing_its_value_prints_only_the_error_line() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    for (args, flag) in [
        (vec!["list", "-p"], "-p"),
        (vec!["list", "--json", "--limit"], "--limit"),
        (vec!["stats", "--project"], "--project"),
    ] {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        let output = sessions::run(&args, cwd.path(), &client).await;
        assert_eq!(output.exit, 2, "{args:?}");
        assert_eq!(output.stdout, "", "{args:?}");
        assert_eq!(
            output.stderr,
            format!("Error: Option '{flag}' requires an argument.\n"),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty(), "usage errors sent no request");
}

/// Click reports a flag given a value with the error line alone, without usage.
#[tokio::test]
async fn flag_given_a_value_prints_only_the_error_line() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    for (args, flag) in [
        (vec!["list", "--json=1"], "--json"),
        (vec!["list", "--help=1"], "--help"),
        (vec!["show", "--json=1", SESSION], "--json"),
        (vec!["stats", "--help=1"], "--help"),
        (vec!["approve-dirty-paths", "--help=1"], "--help"),
    ] {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        let output = sessions::run(&args, cwd.path(), &client).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (
                2,
                "",
                format!("Error: Option '{flag}' does not take a value.\n")
            ),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty(), "usage errors sent no request");
}

/// Click parses every argument before it answers `--help`, so a parse error after `--help`
/// is reported instead of the help text.
#[tokio::test]
async fn help_before_a_parse_error_reports_the_parse_error() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    for (args, syntax) in [
        (vec!["list", "--help", "--bogus"], "list [OPTIONS]"),
        (
            vec!["show", "--help", "--bogus"],
            "show [OPTIONS] SESSION_ID",
        ),
        (vec!["stats", "--help", "--bogus"], "stats [OPTIONS]"),
        (
            vec!["restore", "--help", "--bogus"],
            "restore [OPTIONS] [SESSION_REF]",
        ),
    ] {
        let verb = args[0];
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        let output = sessions::run(&args, cwd.path(), &client).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (
                2,
                "",
                format!(
                    "Usage: gobby sessions {syntax}\nTry 'gobby sessions {verb} --help' for help.\n\nError: No such option '--bogus'.\n"
                )
            ),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty(), "usage errors sent no request");
}
