use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const LIST_PATH: &str = "/api/operator/tasks/list";
const TOOL_PATH: &str = "/api/mcp/gobby-tasks/tools/get_task";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
// The recorded seed's blocked child and its blocker (`seeds/cli_v2_tasks.sql`).
const CHILD: &str = "c2000000-0000-4000-8000-000000000002";
const BLOCKER: &str = "c2000000-0000-4000-8000-000000000003";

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

fn dependencies_path(task: &str) -> String {
    format!("/api/tasks/{task}/dependencies")
}

/// The dependency route names each node, as `enriched_dependency_tree` does.
fn named(id: &str, reference: &str, title: &str) -> Value {
    json!({"id": id, "ref": reference, "title": title, "task_type": "task"})
}

fn found(id: &str, title: &str, state: Value) -> Value {
    json!({"success": true, "result": {"id": id, "title": title, "state": state}})
}

/// The recorded child as the operator list returns it, with its recorded identity.
fn recorded_child() -> Value {
    let golden = CliGolden::load("cli_v2_tasks_blocked_json").expect("recorded blocked JSON");
    let rows: Value = serde_json::from_str(&golden.response.stdout).expect("recorded rows");
    let mut task = rows[0]["task"].clone();
    task["id"] = json!(CHILD);
    task
}

async fn run(daemon: &MockDaemon, arguments: &[&str], cwd: &TempDir) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments: Vec<String> = arguments
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect();
    run_recorded(&arguments, cwd.path(), &client).await
}

fn assert_blocked_list_request(daemon: &MockDaemon, limit: i64) {
    let requests = daemon.requests();
    let request = requests.first().expect("operator list request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, LIST_PATH);
    let body = request.body.as_ref().expect("operator list request body");
    assert_eq!(body["queue"], "blocked");
    assert_eq!(body["limit"], limit);
    assert_eq!(body["all_projects"], false);
    assert_eq!(body["include_ancestors"], false);
    assert_eq!(body["display"], false);
}

#[tokio::test]
async fn blocked_seeded_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_blocked_seeded").expect("recorded blocked text");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": [recorded_child()], "ancestors": []}),
    );
    daemon.enqueue(
        "GET",
        &dependencies_path(CHILD),
        200,
        json!({"id": CHILD, "blockers": [named(BLOCKER, "#3", "Synthetic blocker task")]}),
    );
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        200,
        found(
            BLOCKER,
            "Synthetic blocker task",
            json!({"is_closed": false}),
        ),
    );
    let cwd = project_dir();
    let output = run(
        &daemon,
        &golden.invocation.argv[1..]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        &cwd,
    )
    .await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);

    assert_blocked_list_request(&daemon, 20);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        format!("{}?direction=blockers", dependencies_path(CHILD))
    );
    assert_eq!(requests[2].target, TOOL_PATH);
    assert_eq!(
        requests[2].body,
        Some(json!({"task_id": BLOCKER, "brief": true}))
    );
}

#[tokio::test]
async fn blocked_json_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_blocked_json").expect("recorded blocked JSON");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": [recorded_child()], "ancestors": []}),
    );
    daemon.enqueue(
        "GET",
        &dependencies_path(CHILD),
        200,
        json!({"id": CHILD, "blockers": [named(BLOCKER, "#3", "Synthetic blocker task")]}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["blocked", "--json"], &cwd).await;
    golden.assert_output(
        output.exit,
        &output
            .stdout
            .replace(CHILD, "@uuid:3@")
            .replace(BLOCKER, "@uuid:4@"),
        &output.stderr,
    );
    assert_blocked_list_request(&daemon, 20);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "JSON reads no blocker task");
    assert_eq!(
        requests[1].target,
        format!("{}?direction=blockers", dependencies_path(CHILD))
    );
}

#[tokio::test]
async fn blocked_json_keeps_python_tree_nodes_without_route_names() {
    let task = "a1000000-0000-4000-8000-000000000001";
    let near = "b1000000-0000-4000-8000-000000000001";
    let far = "b2000000-0000-4000-8000-000000000002";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": [{"id": task, "title": "Blocked"}], "ancestors": []}),
    );
    let mut far_node = named(far, "#9", "Far");
    far_node["_truncated"] = json!(true);
    let mut near_node = named(near, "#8", "Near");
    near_node["blockers"] = json!([far_node]);
    daemon.enqueue(
        "GET",
        &dependencies_path(task),
        200,
        json!({"id": task, "blockers": [near_node]}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["blocked", "--json"], &cwd).await;
    let expected = json!([{
        "task": {"id": task, "title": "Blocked"},
        "blocked_by": [{"id": near, "blockers": [{"id": far, "_truncated": true}]}],
    }]);
    assert_eq!(
        output.stdout,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&expected).expect("expected JSON")
        )
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn blocked_text_marks_closed_and_unreadable_blockers_and_escapes_titles() {
    let first = "a1000000-0000-4000-8000-000000000001";
    let second = "a2000000-0000-4000-8000-000000000002";
    let closed = "b1000000-0000-4000-8000-000000000001";
    let missing = "b2000000-0000-4000-8000-000000000002";
    let failing = "b3000000-0000-4000-8000-000000000003";
    let nested = "b4000000-0000-4000-8000-000000000004";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": [
            {"id": first, "title": "Red \u{1b}[31m title"},
            {"id": second, "title": "Held by a merge"},
        ], "ancestors": []}),
    );
    let mut closed_node = named(closed, "#11", "Closed");
    closed_node["blockers"] = json!([named(nested, "#14", "Nested")]);
    daemon.enqueue(
        "GET",
        &dependencies_path(first),
        200,
        json!({"id": first, "blockers": [
            closed_node,
            named(missing, "#12", "Missing"),
            named(failing, "#13", "Failing"),
        ]}),
    );
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        200,
        found(closed, "Closed\u{7}blocker", json!({"is_closed": true})),
    );
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        200,
        json!({"success": false, "result": {"found": false, "error": "Task not found"}}),
    );
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        500,
        json!({"detail": "synthetic failure"}),
    );
    daemon.enqueue(
        "GET",
        &dependencies_path(second),
        200,
        json!({"id": second}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["blocked"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Found 2 blocked tasks:\n",
            "\n\u{25cb} a1000000: Red \\u{1b}[31m title\n",
            "  Blocked by:\n",
            "    \u{2713} b1000000: Closed\\u{7}blocker\n",
            "    ? b2000000: (not found)\n",
            "    ? b3000000: (not found)\n",
            "\n\u{25cb} a2000000: Held by a merge\n",
        )
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 6, "only direct blockers are read");
    let looked_up: Vec<_> = requests
        .iter()
        .filter(|request| request.target == TOOL_PATH)
        .map(|request| request.body.clone().expect("lookup body")["task_id"].clone())
        .collect();
    assert_eq!(looked_up, [json!(closed), json!(missing), json!(failing)]);
}

#[tokio::test]
async fn blocked_reports_an_empty_queue_in_text_and_json() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", LIST_PATH, 200, json!({"rows": [], "ancestors": []}));
    daemon.enqueue("POST", LIST_PATH, 200, json!({"rows": [], "ancestors": []}));
    let cwd = project_dir();
    let text = run(&daemon, &["blocked"], &cwd).await;
    assert_eq!(text.stdout, "No blocked tasks found.\n");
    assert_eq!(text.exit, 0, "{}", text.stderr);
    let json = run(&daemon, &["blocked", "--json"], &cwd).await;
    assert_eq!(json.stdout, "[]\n");
    assert_eq!(json.exit, 0, "{}", json.stderr);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn blocked_sends_the_named_project_and_limit() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", LIST_PATH, 200, json!({"rows": [], "ancestors": []}));
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    let output = run(
        &daemon,
        &["blocked", "-p", PROJECT, "-n", "3", "--json"],
        &cwd,
    )
    .await;
    assert_eq!(output.stdout, "[]\n");
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_blocked_list_request(&daemon, 3);
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test]
async fn blocked_bad_limit_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_blocked_bad_limit").expect("recorded bad limit");
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let arguments: Vec<&str> = golden.invocation.argv[1..]
        .iter()
        .map(String::as_str)
        .collect();
    let output = run(&daemon, &arguments, &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn blocked_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &["blocked", "--help"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Usage: gobby tasks blocked [OPTIONS]\n\n",
            "  List blocked tasks with what blocks them.\n\n",
            "Options:\n",
            "  -n, --limit INTEGER  Max results\n",
            "  -p, --project TEXT   Filter by project (name or UUID)\n",
            "  --json               Output as JSON\n",
            "  --help               Show this message and exit.\n",
        )
    );
    assert_eq!(output.exit, 0);
    assert!(daemon.requests().is_empty());
}

/// Click prints its usage header for unknown options and extra arguments, and only the
/// error line for an option that lacks or refuses a value.
#[tokio::test]
async fn listing_verbs_word_usage_errors_as_click_does() {
    let header = |verb: &str| {
        format!(
            "Usage: gobby tasks {verb} [OPTIONS]\nTry 'gobby tasks {verb} --help' for help.\n\n"
        )
    };
    let cases: [(&[&str], String); 10] = [
        (
            &["blocked", "--bogus"],
            format!("{}Error: No such option '--bogus'.\n", header("blocked")),
        ),
        (
            &["blocked", "extra"],
            format!(
                "{}Error: Got unexpected extra argument (extra)\n",
                header("blocked")
            ),
        ),
        (
            &["blocked", "-n"],
            "Error: Option '-n' requires an argument.\n".into(),
        ),
        (
            &["blocked", "--json=x"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            &["ready", "--bogus"],
            format!("{}Error: No such option '--bogus'.\n", header("ready")),
        ),
        (
            &["ready", "-n"],
            "Error: Option '-n' requires an argument.\n".into(),
        ),
        (
            &["ready", "--json=x"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            &["list", "--bogus"],
            format!("{}Error: No such option '--bogus'.\n", header("list")),
        ),
        (
            &["list", "--json=x"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            &["list", "--bo\u{1b}gus"],
            format!(
                "{}Error: No such option '--bo\\u{{1b}}gus'.\n",
                header("list")
            ),
        ),
    ];
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for (arguments, stderr) in cases {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, stderr, "{arguments:?}");
        assert_eq!(output.exit, 2, "{arguments:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
    }
    assert!(daemon.requests().is_empty());
}
