use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient};
use crate::mock_daemon::MockDaemon;

const LIST_PATH: &str = "/api/operator/tasks/list";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let marker = cwd.path().join(".gobby");
    std::fs::create_dir(&marker).expect("project marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("project marker");
    cwd
}

fn ready_rows() -> Value {
    let fixture = CliGolden::load("cli_v2_tasks_ready_json_flat").expect("recorded ready JSON");
    serde_json::from_str(&fixture.response.stdout).expect("recorded ready rows")
}

async fn replay(case: &str, expected_request: Option<(bool, bool)>) -> usize {
    let golden = CliGolden::load(case).expect("recorded ready case");
    let daemon = MockDaemon::start("operator").await;
    if expected_request.is_some() {
        daemon.enqueue(
            "POST",
            LIST_PATH,
            200,
            json!({"rows": ready_rows(), "ancestors": []}),
        );
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = run_recorded(&golden.invocation.argv[1..], cwd.path(), &client).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);

    let requests = daemon.requests();
    if let Some((display, include_ancestors)) = expected_request {
        let request = requests.first().expect("operator list request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, LIST_PATH);
        let body = request.body.as_ref().expect("operator list request body");
        assert_eq!(body["queue"], "ready");
        assert_eq!(body["limit"], 10);
        assert_eq!(body["all_projects"], false);
        assert_eq!(body["display"], display);
        assert_eq!(body["include_ancestors"], include_ancestors);
    }
    requests.len()
}

#[tokio::test]
async fn ready_seeded_matches_recorded_cli() {
    let requests = replay("cli_v2_tasks_ready_seeded", Some((true, true))).await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn ready_flat_json_matches_recorded_cli() {
    let requests = replay("cli_v2_tasks_ready_json_flat", Some((false, false))).await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn ready_bad_limit_matches_recorded_cli() {
    let requests = replay("cli_v2_tasks_ready_bad_limit", None).await;
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn ready_flat_text_keeps_queue_order_without_project_headers() {
    let golden = CliGolden::load("cli_v2_tasks_ready_seeded").expect("recorded ready text");
    let mut rows = ready_rows();
    rows[1]["parent_task_id"] = rows[0]["id"].clone();
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": rows, "ancestors": []}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    let output = run_recorded(&["ready".into(), "--flat".into()], cwd.path(), &client).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0]
        .body
        .as_ref()
        .expect("operator list request body");
    assert_eq!(body["include_ancestors"], false);
    assert_eq!(body["all_projects"], true);
}

#[tokio::test]
async fn ready_sends_project_priority_and_type_filters_with_the_limit() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", LIST_PATH, 200, json!({"rows": [], "ancestors": []}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    let args = [
        "ready",
        "-p",
        PROJECT,
        "--priority",
        "2",
        "-t",
        "task",
        "-n",
        "1",
        "--json",
    ]
    .map(str::to_owned);
    let output = run_recorded(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(output.stdout, "[]\n");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0]
        .body
        .as_ref()
        .expect("operator list request body");
    assert_eq!(body["queue"], "ready");
    assert_eq!(body["priority"], 2);
    assert_eq!(body["task_type"], "task");
    assert_eq!(body["limit"], 1);
    assert_eq!(body["all_projects"], false);
}
