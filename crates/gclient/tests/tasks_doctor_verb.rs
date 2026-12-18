use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const DOCTOR_TOOL: &str = "/api/mcp/gobby-tasks-ops/tools/doctor_tasks";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const USAGE: &str = concat!(
    "Usage: gobby tasks doctor [OPTIONS]\n",
    "Try 'gobby tasks doctor --help' for help.\n\n",
);
const ISSUES: &str = "\nIssues found. Run 'gobby tasks clean' to fix fixable issues.\n";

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

/// The route's reply for a clean report: `bare` drops the tool's `success: true`, and the
/// REST shape wraps what remains.
fn clean() -> Value {
    json!({
        "success": true,
        "result": {"orphan_dependencies": [], "invalid_projects": [], "cycles": []},
    })
}

/// The route's reply for a report with issues: the tool's `success: false` keeps the
/// report at the top level.
fn issues(orphans: Value, invalid_projects: Value, cycles: Value) -> Value {
    json!({
        "success": false,
        "orphan_dependencies": orphans,
        "invalid_projects": invalid_projects,
        "cycles": cycles,
    })
}

async fn run(daemon: &MockDaemon, arguments: &[&str], cwd: &TempDir) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments: Vec<String> = arguments
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect();
    run_recorded(&arguments, cwd.path(), &client).await
}

fn golden_arguments(golden: &CliGolden) -> Vec<&str> {
    golden.invocation.argv[1..]
        .iter()
        .map(String::as_str)
        .collect()
}

fn bodies(daemon: &MockDaemon) -> Vec<Value> {
    daemon
        .requests()
        .iter()
        .map(|request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.target, DOCTOR_TOOL);
            assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
            request.body.clone().expect("tool arguments")
        })
        .collect()
}

#[tokio::test]
async fn doctor_clean_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_doctor_seeded").expect("recorded clean doctor");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", DOCTOR_TOOL, 200, clean());
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(bodies(&daemon), [json!({})]);
}

#[tokio::test]
async fn doctor_extra_argument_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_doctor_extra_argument")
        .expect("recorded doctor extra argument");
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn doctor_reports_issues_on_stderr_and_exits_1_as_python_does() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        DOCTOR_TOOL,
        200,
        issues(
            json!([
                {"id": 7, "task_id": "t-a", "depends_on": "t-gone", "dep_type": "blocks"},
                {"id": "d-8", "task_id": "t-gone", "depends_on": "t-b", "dep_type": "blocks"},
            ]),
            json!([]),
            json!([["t-a", "t-b", "t-a"], ["t-c", "t-c"]]),
        ),
    );
    daemon.enqueue(
        "POST",
        DOCTOR_TOOL,
        200,
        issues(
            json!([]),
            json!([
                {"id": "t-x", "title": "Red \u{1b}[31m flag", "project_id": "p-gone"},
                {"id": "t-y", "title": "No project", "project_id": null},
            ]),
            json!([]),
        ),
    );
    let cwd = project_dir();

    let output = run(&daemon, &["doctor"], &cwd).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        format!("\u{2713} No invalid projects\n{ISSUES}")
    );
    assert_eq!(
        output.stderr,
        concat!(
            "Found 2 orphan dependencies:\n",
            "  Dependency 7: t-a -> t-gone\n",
            "  Dependency d-8: t-gone -> t-b\n",
            "Found 2 dependency cycles:\n",
            "  Cycle: t-a -> t-b -> t-a\n",
            "  Cycle: t-c -> t-c\n",
        )
    );

    let output = run(&daemon, &["doctor"], &cwd).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stdout,
        format!("\u{2713} No orphan dependencies\n\u{2713} No dependency cycles\n{ISSUES}")
    );
    assert_eq!(
        output.stderr,
        concat!(
            "Found 2 tasks with invalid projects:\n",
            "  Task t-x: Red \\u{1b}[31m flag (Project ID: p-gone)\n",
            "  Task t-y: No project (Project ID: None)\n",
        )
    );
    assert_eq!(bodies(&daemon), [json!({}), json!({})]);
}

#[tokio::test]
async fn doctor_reports_a_refusal_escaped_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        DOCTOR_TOOL,
        200,
        json!({"success": false, "error": "refused \u{1b}[2J here"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["doctor"], &cwd).await;
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    assert!(
        output.stderr.contains("refused \\u{1b}[2J here"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains('\u{1b}'), "{}", output.stderr);
}

#[tokio::test]
async fn doctor_reports_a_server_error_by_status_alone() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        DOCTOR_TOOL,
        500,
        json!({"detail": "backend said s3cret"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["doctor"], &cwd).await;
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
    assert!(!output.stderr.contains("s3cret"), "{}", output.stderr);
}

#[tokio::test]
async fn doctor_refuses_a_malformed_reply_without_stdout() {
    let orphan = json!({"id": 1, "task_id": "t-a", "depends_on": "t-b", "dep_type": "blocks"});
    let cases = [
        // A clean envelope whose report is not clean.
        json!({"success": true, "result": {
            "orphan_dependencies": [orphan.clone()], "invalid_projects": [], "cycles": [],
        }}),
        // A failed envelope whose report is clean.
        issues(json!([]), json!([]), json!([])),
        // A clean envelope missing a section.
        json!({"success": true, "result": {"orphan_dependencies": [], "cycles": []}}),
        // A report missing a section.
        json!({"success": false, "orphan_dependencies": [orphan.clone()], "cycles": []}),
        json!({"success": true, "result": []}),
        json!({"success": true}),
        json!({"orphan_dependencies": [], "invalid_projects": [], "cycles": []}),
        json!([]),
        issues(json!([{"id": 1, "task_id": "t-a"}]), json!([]), json!([])),
        issues(
            json!([{"id": [1], "task_id": "t-a", "depends_on": "t-b"}]),
            json!([]),
            json!([]),
        ),
        issues(
            json!([]),
            json!([{"id": "t-x", "title": {}, "project_id": "p"}]),
            json!([]),
        ),
        issues(json!([]), json!([]), json!(["t-a"])),
        issues(json!([]), json!([]), json!([["t-a", 3]])),
        issues(json!({}), json!([]), json!([])),
    ];
    let daemon = MockDaemon::start("operator").await;
    for reply in &cases {
        daemon.enqueue("POST", DOCTOR_TOOL, 200, reply.clone());
    }
    let cwd = project_dir();
    for reply in &cases {
        let output = run(&daemon, &["doctor"], &cwd).await;
        assert_eq!((output.exit, output.stdout.as_str()), (3, ""), "{reply}");
    }
}

#[tokio::test]
async fn doctor_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &["doctor", "--help"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Usage: gobby tasks doctor [OPTIONS]\n\n",
            "  Validate task data integrity.\n\n",
            "Options:\n",
            "  --help  Show this message and exit.\n",
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn doctor_words_usage_errors_as_click_does() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for (arguments, stderr) in [
        (
            &["doctor", "--x"][..],
            format!("{USAGE}Error: No such option '--x'.\n"),
        ),
        (
            &["doctor", "-p", "x"],
            format!("{USAGE}Error: No such option '-p'.\n"),
        ),
        (
            &["doctor", "--help=1"],
            "Error: Option '--help' does not take a value.\n".to_owned(),
        ),
        (
            &["doctor", "a", "b"],
            format!("{USAGE}Error: Got unexpected extra arguments (a b)\n"),
        ),
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (2, "", stderr.as_str()),
            "{arguments:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}
