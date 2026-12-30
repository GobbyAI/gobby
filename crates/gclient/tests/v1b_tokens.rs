//! Operator token ledger and quota contract replay against a loopback daemon.

use std::process::Output;

use serde_json::{json, Value};

use super::config_verb::OperatorProgram;
use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

const TOKEN: &str = "tokens-fixture-operator";
const LEDGER: &str = "/api/admin/usage/ledger";
const TASK_LOOKUP: &str = "/api/mcp/gobby-tasks/tools/get_task";

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v1b_tokens_{name}")).expect("read token CLI golden")
}

async fn run(daemon: &MockDaemon, args: &[&str]) -> Output {
    OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), args)
        .await
}

async fn replay(daemon: &MockDaemon, golden: &CliGolden) -> Output {
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    run(daemon, &args).await
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).expect("UTF-8 stderr")
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("UTF-8 stdout")
}

fn assert_golden(golden: &CliGolden, output: &Output) {
    golden.assert_output(
        output.status.code().expect("normal exit"),
        stdout(output),
        stderr(output),
    );
}

fn recorded_body(source: &str) -> Value {
    let mut recording: Value = serde_json::from_str(source).expect("read HTTP recording");
    assert_eq!(recording["response"]["status"], 200);
    let body = recording["response"]["body"].take();
    assert!(body.is_object());
    body
}

#[tokio::test]
async fn help_and_usage_match_existing_cli_goldens_without_requests() {
    let daemon = MockDaemon::start(TOKEN).await;
    for name in [
        "help",
        "unknown_subcommand",
        "ledger_no_scope",
        "quota_unknown_option",
    ] {
        let golden = golden(name);
        assert_golden(&golden, &replay(&daemon, &golden).await);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn quota_replays_the_unknown_provider_golden() {
    let daemon = MockDaemon::start(TOKEN).await;
    let golden = golden("quota_unknown_provider");
    let provider = &golden.invocation.argv[2];
    let mut answer = recorded_body(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_empty.json"
    ));
    answer["provider"] = json!(provider);
    answer["reason"] = json!(format!("no {provider} quota observation"));
    let path = format!("/api/providers/{provider}/usage");
    daemon.enqueue("GET", &path, 200, answer);
    assert_golden(&golden, &replay(&daemon, &golden).await);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, path);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer tokens-fixture-operator")
    );
}

#[tokio::test]
async fn quota_uses_default_provider_order_and_stops_at_a_redacted_refusal() {
    let daemon = MockDaemon::start(TOKEN).await;
    let path = "/api/providers/claude/usage";
    daemon.enqueue("GET", path, 500, json!({"detail": "fixture-private"}));

    let output = run(&daemon, &["tokens", "quota"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "Error: claude: daemon returned HTTP 500\n");
    assert!(stdout(&output).is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, path);
}

#[tokio::test]
async fn ledger_replays_the_absent_task_golden_without_a_ledger_read() {
    let daemon = MockDaemon::start(TOKEN).await;
    let golden = golden("ledger_absent_task");
    let task = &golden.invocation.argv[3];
    daemon.enqueue(
        "POST",
        TASK_LOOKUP,
        200,
        json!({"success": false, "result": {"found": false, "error": "task not found"}}),
    );

    let output = replay(&daemon, &golden).await;
    assert_eq!(output.status.code(), Some(golden.response.exit));
    assert_eq!(stdout(&output), golden.response.stdout);
    assert_eq!(
        stderr(&output),
        golden.response.stderr.replace("@uuid:1@", task)
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, TASK_LOOKUP);
    assert_eq!(
        requests[0].body.as_ref().expect("lookup body")["task_id"],
        *task
    );
}

#[tokio::test]
async fn ledger_pages_the_resolved_task_and_preserves_recorded_json_fields() {
    let daemon = MockDaemon::start(TOKEN).await;
    let page = recorded_body(include_str!(
        "../../../tests/contracts/v3/obs_usage_ledger_task.json"
    ));
    let task_id = page["scope"]["task_id"].as_str().expect("recorded task id");
    daemon.enqueue(
        "POST",
        TASK_LOOKUP,
        200,
        json!({"success": true, "result": {"id": task_id}}),
    );
    daemon.enqueue("GET", LEDGER, 200, page.clone());

    let output = run(
        &daemon,
        &[
            "tokens",
            "ledger",
            "--task",
            task_id,
            "--cursor",
            "cursor+/=",
            "--limit",
            "2",
            "--json",
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stderr(&output).is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(stdout(&output)).expect("ledger output JSON"),
        page
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, TASK_LOOKUP);
    let (path, query) = requests[1].target.split_once('?').expect("ledger query");
    assert_eq!(path, LEDGER);
    let mut query: Vec<_> = query.split('&').collect();
    query.sort_unstable();
    assert_eq!(
        query,
        [
            "cursor=cursor%2B%2F%3D",
            "limit=2",
            &format!("task_id={task_id}")
        ]
    );
}
