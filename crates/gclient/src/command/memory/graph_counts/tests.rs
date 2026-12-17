use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::command::memory::run;
use crate::command::memory::tests::{CONTROL_TEXT, ESCAPED_TEXT};
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const HEALTH: &str = "/api/health";
const COUNTS: &str = "/api/memories/graph/counts";
const PROJECT: &str = "e0ced3b4-ff4b-481d-b40a-74eed09ac926";

async fn graph_counts_with_held_response(path: &str, elapsed: Duration) -> OperatorOutput {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    if path == COUNTS {
        daemon.enqueue("GET", HEALTH, 200, json!({"healthy": true}));
    }
    let release = daemon.enqueue_held("GET", path, 200, json!({"total_nodes": 6}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["graph-counts", "--json"].map(str::to_owned);
    let release_after_elapsed = async {
        tokio::time::timeout(
            Duration::from_secs(5),
            daemon.wait_for_request(|request| request.method == "GET" && request.target == path),
        )
        .await
        .expect("held graph-counts request reached the mock daemon");

        // The request is in flight. Advance the response deadline without
        // advancing the preceding loopback connection or health check.
        tokio::time::pause();
        tokio::time::advance(elapsed).await;
        tokio::time::resume();
        release.notify_one();
    };
    let (output, ()) = tokio::join!(run(&args, cwd.path(), &client), release_after_elapsed);
    output
}

#[tokio::test]
async fn counts_response_can_exceed_the_default_request_deadline() {
    let output = graph_counts_with_held_response(COUNTS, Duration::from_secs(27)).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: "{\"total_nodes\": 6}\n".into(),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn counts_response_still_has_a_deadline() {
    let output = graph_counts_with_held_response(COUNTS, Duration::from_secs(33)).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        "Error: Could not reach daemon — is it running? (daemon request timed out)\n",
    );
}

#[tokio::test]
async fn health_request_retains_the_default_deadline() {
    let output = graph_counts_with_held_response(HEALTH, Duration::from_secs(8)).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stderr,
        "Error: Daemon not running: daemon request timed out\n"
    );
}

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let marker = cwd.path().join(".gobby");
    std::fs::create_dir(&marker).expect("project marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("project marker");
    cwd
}

async fn replay(case: &str, daemon: &MockDaemon) -> (CliGolden, OperatorOutput) {
    let golden = CliGolden::load(case).expect("recorded graph-counts case");
    let (group, args) = golden.invocation.argv.split_first().expect("memory group");
    assert_eq!(group, "memory");
    assert!(golden.invocation.stdin.is_none());
    let cwd = if golden.invocation.cwd.as_deref() == Some("project") {
        project_dir()
    } else {
        tempfile::tempdir().expect("isolated working directory")
    };
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(args, cwd.path(), &client).await;
    (golden, output)
}

#[tokio::test]
async fn unconfigured_graph_counts_matches_recording_and_omits_implicit_project() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", HEALTH, 200, json!({"healthy": true}));
    daemon.enqueue(
        "GET",
        COUNTS,
        404,
        json!({"detail": "FalkorDB not configured"}),
    );
    let (golden, output) = replay("cli_v4_memory_graph_counts_unconfigured", &daemon).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, HEALTH);
    assert_eq!(requests[1].target, COUNTS);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].body, None);
}

#[tokio::test]
async fn unknown_graph_counts_option_matches_recording_without_a_request() {
    let daemon = MockDaemon::start("operator").await;
    let (golden, output) = replay("cli_v4_memory_graph_counts_unknown_option", &daemon).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn graph_counts_uses_the_explicit_project_and_renders_human_output() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", HEALTH, 200, json!({"healthy": true}));
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "synthetic-project"}]),
    );
    daemon.enqueue(
        "GET",
        COUNTS,
        200,
        json!({
            "graph": "synthetic-graph",
            "total_nodes": 6,
            "memory_nodes": 1,
            "entity_nodes": 2,
            "code_symbol_nodes": 3,
            "relationships": 15,
            "entity_relationships": 4,
            "mentioned_in_relationships": 5,
            "relates_to_code_relationships": 6
        }),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["graph-counts", "-p", "synthetic-project"].map(str::to_owned);
    let output = run(&args, cwd.path(), &client).await;
    let expected = format!(
        "Knowledge graph counts for project {PROJECT}:\n  Graph: synthetic-graph\n  Nodes: 6 total\n    Memory: 1\n    Entity: 2\n    CodeSymbol: 3\n  Relationships: 15 total\n    Entity: 4\n    MENTIONED_IN: 5\n    RELATES_TO_CODE: 6\n"
    );
    assert_eq!(
        output,
        OperatorOutput {
            stdout: expected,
            ..OperatorOutput::default()
        },
    );
    let requests = daemon.requests();
    let target = format!("{COUNTS}?project_id={PROJECT}");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.target.as_str())
            .collect::<Vec<_>>(),
        [HEALTH, "/api/projects", target.as_str()],
    );
}

#[tokio::test]
async fn graph_counts_json_preserves_the_response_with_sorted_keys() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", HEALTH, 200, json!({"healthy": true}));
    daemon.enqueue(
        "GET",
        COUNTS,
        200,
        json!({"total_nodes": 6, "graph": "mémoires", "entity_nodes": 2}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["graph-counts", "--json"].map(str::to_owned);
    let output = run(&args, cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: "{\"entity_nodes\": 2, \"graph\": \"m\\u00e9moires\", \"total_nodes\": 6}\n"
                .into(),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn unhealthy_daemon_stops_before_the_graph_request() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", HEALTH, 503, json!({"healthy": false}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["graph-counts".into()], cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stderr: "Error: Daemon not running: HTTP 503\n".into(),
            ..OperatorOutput::default()
        },
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, HEALTH);
}

#[tokio::test]
async fn explicitly_empty_graph_scope_is_a_usage_error_without_a_request() {
    let cwd = project_dir();
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["graph-counts", "--project="].map(str::to_owned);
    let output = run(&args, cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 2,
            stderr: "Error: Project reference is empty.\n".into(),
            ..OperatorOutput::default()
        },
    );
    assert!(daemon.requests().is_empty());
}

async fn counts_with_response(status: u16, body: Value, options: &[&str]) -> OperatorOutput {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", HEALTH, 200, json!({"healthy": true}));
    daemon.enqueue("GET", COUNTS, status, body);
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = std::iter::once("graph-counts")
        .chain(options.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    run(&args, cwd.path(), &client).await
}

#[tokio::test]
async fn graph_counts_escapes_the_human_graph_name() {
    let output = counts_with_response(200, json!({"graph": CONTROL_TEXT}), &[]).await;
    assert_eq!(output.exit, 0);
    let graph_line = format!("  Graph: {ESCAPED_TEXT}");
    assert_eq!(output.stdout.lines().nth(1), Some(graph_line.as_str()));
}

#[tokio::test]
async fn graph_counts_escapes_http_error_keys_and_values() {
    let output = counts_with_response(500, json!({(CONTROL_TEXT): CONTROL_TEXT}), &[]).await;
    assert_eq!(output.exit, 1);
    let field = r"mémoires\u001b[31m\r\n\u{85}\u{2028}\u{202e}";
    assert_eq!(
        output.stderr,
        format!("Error: Count failed (HTTP 500): {{\"{field}\":\"{field}\"}}\n"),
    );
}

#[tokio::test]
async fn graph_counts_does_not_print_a_gateway_error_body() {
    for status in [502, 503] {
        let output = counts_with_response(status, json!({"error": "synthetic"}), &[]).await;
        assert_eq!(output.exit, 1);
        assert_eq!(
            output.stderr,
            format!("Error: Count failed (HTTP {status}): non-JSON response\n"),
        );
    }
}

#[tokio::test]
async fn graph_counts_json_round_trips_control_characters() {
    let body = json!({"graph": CONTROL_TEXT, (CONTROL_TEXT): CONTROL_TEXT});
    let output = counts_with_response(200, body.clone(), &["--json"]).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    let line = output
        .stdout
        .strip_suffix('\n')
        .expect("JSON line terminator");
    assert!(line
        .bytes()
        .all(|byte| byte.is_ascii_graphic() || byte == b' '));
    assert_eq!(
        serde_json::from_str::<Value>(line).expect("valid JSON"),
        body
    );
}
