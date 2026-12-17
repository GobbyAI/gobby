use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const STATS_TOOL: &str = "/api/mcp/gobby-tasks-ops/tools/get_task_stats";
const PROJECTS: &str = "/api/projects";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const NO_PROJECT: &str = concat!(
    "Usage: gobby tasks stats [OPTIONS]\n",
    "Try 'gobby tasks stats --help' for help.\n\n",
    "Error: No project found; pass -p/--project or run inside a project.\n",
);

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

/// The recorded seed's counts, with `by_type` in the order Python's hierarchy walk
/// meets each type (`seeds/cli_v2_tasks.sql`).
fn recorded_stats() -> Value {
    json!({
        "total": 6,
        "by_state": {
            "blocked": 1, "closed": 1, "deferred": 0, "escalated": 1,
            "in_progress": 0, "needs_human": 0, "open": 3,
        },
        "by_priority": {
            "critical": 0, "high": 1, "medium": 3, "low": 2, "backlog": 0, "other": 0,
        },
        "by_type": {"epic": 1, "task": 2, "bug": 1, "feature": 1, "chore": 1},
        "claimed": 0,
        "unclaimed": 5,
        "closed": 1,
        "escalated": 1,
        "ready": 3,
        "blocked": 1,
    })
}

/// The per-tool route's success envelope (`rest_shapes::shape`).
fn answered(stats: Value) -> Value {
    json!({"success": true, "result": stats})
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

fn assert_one_stats_request(daemon: &MockDaemon, project: &str) {
    let requests = daemon.requests();
    let stats: Vec<_> = requests
        .iter()
        .filter(|request| request.target == STATS_TOOL)
        .collect();
    assert_eq!(stats.len(), 1, "one stats call");
    assert_eq!(stats[0].method, "POST");
    assert_eq!(stats[0].body, Some(json!({"project": project})));
}

#[tokio::test]
async fn stats_seeded_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_stats_seeded").expect("recorded stats text");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", STATS_TOOL, 200, answered(recorded_stats()));
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_one_stats_request(&daemon, PROJECT);
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test]
async fn stats_json_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_stats_json").expect("recorded stats JSON");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", STATS_TOOL, 200, answered(recorded_stats()));
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_one_stats_request(&daemon, PROJECT);
}

/// The JSON view is Python's fixed shape: its key order, states sorted by name, and
/// nothing the daemon adds.
#[tokio::test]
async fn stats_json_keeps_python_shape_whatever_the_reply_order() {
    let golden = CliGolden::load("cli_v2_tasks_stats_json").expect("recorded stats JSON");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        STATS_TOOL,
        200,
        answered(json!({
            "blocked": 1,
            "ready": 3,
            "extra": "dropped",
            "escalated": 1,
            "closed": 1,
            "unclaimed": 5,
            "claimed": 0,
            "by_type": {"epic": 1, "task": 2, "bug": 1, "feature": 1, "chore": 1},
            "by_priority": {
                "other": 0, "backlog": 0, "low": 2, "medium": 3, "high": 1, "critical": 0,
            },
            "by_state": {
                "open": 3, "needs_human": 0, "in_progress": 0, "escalated": 1,
                "deferred": 0, "closed": 1, "blocked": 1,
            },
            "total": 6,
        })),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["stats", "--json"], &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn stats_sends_the_named_project() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        PROJECTS,
        200,
        json!([{"id": PROJECT, "name": "demo"}]),
    );
    daemon.enqueue("POST", STATS_TOOL, 200, answered(recorded_stats()));
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    let output = run(&daemon, &["stats", "-p", "demo", "--json"], &cwd).await;
    assert!(
        output.stdout.starts_with("{\n  \"total\": 6,\n"),
        "{}",
        output.stdout
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_one_stats_request(&daemon, PROJECT);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn stats_reports_an_unknown_project_name_from_the_resolver() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        PROJECTS,
        200,
        json!([{"id": PROJECT, "name": "demo"}]),
    );
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    let output = run(&daemon, &["stats", "--project", "mis\u{1b}sing"], &cwd).await;
    assert_eq!(output.stderr, "unknown project: mis\\u{1b}sing\n");
    assert_eq!(output.exit, 2);
    assert_eq!(output.stdout, "");
    assert_eq!(daemon.requests().len(), 1, "no stats call");
}

/// Ruling (a): with no project resolved, refuse instead of counting every project.
#[tokio::test]
async fn stats_refuses_without_a_project() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = tempfile::tempdir().expect("cwd outside a project");
    for arguments in [&["stats"][..], &["stats", "--json"][..]] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, NO_PROJECT);
        assert_eq!(output.exit, 2);
        assert_eq!(output.stdout, "");
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn stats_reports_a_failed_tool_call_escaped_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        STATS_TOOL,
        200,
        json!({"success": false, "error": "Project not found: x\u{1b}[31m"}),
    );
    daemon.enqueue(
        "POST",
        STATS_TOOL,
        200,
        json!({
            "success": false,
            "error": "Project not found: x\u{1b}[31m",
            "result": {"isError": true},
        }),
    );
    let cwd = project_dir();
    for arguments in [&["stats"][..], &["stats", "--json"][..]] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, "Project not found: x\\u{1b}[31m\n");
        assert_eq!(output.exit, 1);
        assert_eq!(output.stdout, "");
    }
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn stats_refuses_a_malformed_reply_without_stdout() {
    let mut fractional = recorded_stats();
    fractional["by_state"]["open"] = json!(1.5);
    let mut wordy = recorded_stats();
    wordy["by_type"]["task"] = json!("two");
    let mut missing = recorded_stats();
    missing
        .as_object_mut()
        .expect("stats object")
        .remove("ready");
    let replies = [
        json!({"success": true, "result": "not stats"}),
        answered(fractional),
        answered(wordy),
        answered(missing),
    ];
    let daemon = MockDaemon::start("operator").await;
    for reply in &replies {
        daemon.enqueue("POST", STATS_TOOL, 200, reply.clone());
    }
    let cwd = project_dir();
    for _ in &replies {
        let output = run(&daemon, &["stats"], &cwd).await;
        assert_eq!(output.stderr, "invalid task stats response\n");
        assert_eq!(output.exit, 3);
        assert_eq!(output.stdout, "");
    }
}

#[tokio::test]
async fn stats_reports_a_server_error_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        STATS_TOOL,
        500,
        json!({"detail": "synthetic failure"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["stats"], &cwd).await;
    assert_one_stats_request(&daemon, PROJECT);
    assert_eq!(output.stdout, "");
    assert_ne!(output.exit, 0);
    assert!(!output.stderr.is_empty());
}

/// Text titles each state and escapes every daemon name; types with equal counts keep
/// the reply's order, and a project with no typed task prints no type section.
#[tokio::test]
async fn stats_text_escapes_names_and_keeps_equal_counts_in_reply_order() {
    let mut stats = recorded_stats();
    stats["by_type"] = json!({"z\u{1b}eta": 1, "alpha": 3, "mid": 1});
    let mut untyped = recorded_stats();
    untyped["by_type"] = json!({});
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", STATS_TOOL, 200, answered(stats));
    daemon.enqueue("POST", STATS_TOOL, 200, answered(untyped));
    let cwd = project_dir();
    let typed = run(&daemon, &["stats"], &cwd).await;
    assert!(
        typed.stdout.ends_with(concat!(
            "  Other Priority: 0\n",
            "\n  By Type:\n",
            "    alpha: 3\n",
            "    z\\u{1b}eta: 1\n",
            "    mid: 1\n",
        )),
        "{}",
        typed.stdout
    );
    assert!(typed
        .stdout
        .contains("    In Progress: 0\n    Needs Human: 0\n"));
    assert_eq!(typed.exit, 0, "{}", typed.stderr);
    let bare = run(&daemon, &["stats"], &cwd).await;
    assert!(
        bare.stdout.ends_with("  Other Priority: 0\n"),
        "{}",
        bare.stdout
    );
    assert_eq!(bare.exit, 0, "{}", bare.stderr);
}

/// Python's `json.dumps` escapes non-ASCII (`ensure_ascii`).
#[tokio::test]
async fn stats_json_escapes_non_ascii_names_as_python_does() {
    let mut stats = recorded_stats();
    stats["by_type"] = json!({"caf\u{e9}": 1});
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", STATS_TOOL, 200, answered(stats));
    let cwd = project_dir();
    let output = run(&daemon, &["stats", "--json"], &cwd).await;
    assert!(
        output
            .stdout
            .contains("  \"by_type\": {\n    \"caf\\u00e9\": 1\n  },\n"),
        "{}",
        output.stdout
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
}

#[tokio::test]
async fn stats_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &["stats", "--help"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Usage: gobby tasks stats [OPTIONS]\n\n",
            "  Show task statistics.\n\n",
            "Options:\n",
            "  -p, --project TEXT  Filter by project (name or UUID)\n",
            "  --json              Output as JSON\n",
            "  --help              Show this message and exit.\n",
        )
    );
    assert_eq!(output.exit, 0);
    assert!(daemon.requests().is_empty());
}

/// Click prints its usage header for unknown options and extra arguments, and only the
/// error line for an option that lacks or refuses a value.
#[tokio::test]
async fn stats_words_usage_errors_as_click_does() {
    let header = "Usage: gobby tasks stats [OPTIONS]\nTry 'gobby tasks stats --help' for help.\n\n";
    let cases: [(&[&str], String); 5] = [
        (
            &["stats", "--bogus"],
            format!("{header}Error: No such option '--bogus'.\n"),
        ),
        (
            &["stats", "extra"],
            format!("{header}Error: Got unexpected extra argument (extra)\n"),
        ),
        (
            &["stats", "-p"],
            "Error: Option '-p' requires an argument.\n".into(),
        ),
        (
            &["stats", "--json=x"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            &["stats", "--bo\u{1b}gus"],
            format!("{header}Error: No such option '--bo\\u{{1b}}gus'.\n"),
        ),
    ];
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for (arguments, expected) in cases {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, expected, "{arguments:?}");
        assert_eq!(output.exit, 2, "{arguments:?}");
        assert_eq!(output.stdout, "", "{arguments:?}");
    }
    assert!(daemon.requests().is_empty());
}
