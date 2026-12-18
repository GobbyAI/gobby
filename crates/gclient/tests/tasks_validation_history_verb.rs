use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const TASK_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_task";
const HISTORY_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_validation_history";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
/// The recorded seed's task `#3`.
const TASK: &str = "c2000000-0000-4000-8000-000000000003";
const USAGE: &str = concat!(
    "Usage: gobby tasks validation-history [OPTIONS] TASK\n",
    "Try 'gobby tasks validation-history --help' for help.\n\n",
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

/// The brief `get_task` reply that resolves a reference to `id`.
fn resolved(id: &str) -> Value {
    json!({
        "success": true,
        "result": {
            "id": id,
            "ref": "#3",
            "title": "Synthetic blocker task",
            "state": {"name": "open", "is_claimed": false, "is_closed": false},
        },
    })
}

/// The per-tool route's success envelope around a validation history.
fn history(task_id: &str, iterations: Value) -> Value {
    json!({"success": true, "result": {"task_id": task_id, "iterations": iterations}})
}

/// One iteration as the native tool returns it (`gtasks::write::ops::validation_history`).
fn iteration(number: i64, status: &str, feedback: Value, issues: Value, created_at: &str) -> Value {
    json!({
        "iteration": number,
        "status": status,
        "feedback": feedback,
        "issues": issues,
        "created_at": created_at,
    })
}

fn enqueue(daemon: &MockDaemon, reply: Value) {
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(TASK));
    daemon.enqueue("POST", HISTORY_TOOL, 200, reply);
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

fn bodies(daemon: &MockDaemon, target: &str) -> Vec<Value> {
    daemon
        .requests()
        .iter()
        .filter(|request| request.target == target)
        .map(|request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
            request.body.clone().expect("tool arguments")
        })
        .collect()
}

#[tokio::test]
async fn validation_history_empty_matches_recorded_cli() {
    let golden =
        CliGolden::load("cli_v2_tasks_validation_history_empty").expect("recorded empty history");
    let daemon = MockDaemon::start("operator").await;
    enqueue(&daemon, history(TASK, json!([])));
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": "#3", "brief": true})]
    );
    assert_eq!(bodies(&daemon, HISTORY_TOOL), [json!({"task_id": TASK})]);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn validation_history_json_matches_recorded_cli() {
    let golden =
        CliGolden::load("cli_v2_tasks_validation_history_json").expect("recorded history JSON");
    let daemon = MockDaemon::start("operator").await;
    enqueue(&daemon, history(TASK, json!([])));
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(TASK, "@uuid:1@"),
        &output.stderr,
    );
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": "#3", "brief": true})]
    );
    assert_eq!(bodies(&daemon, HISTORY_TOOL), [json!({"task_id": TASK})]);
}

/// Python reports an unresolved task on stderr and still exits 0.
#[tokio::test]
async fn validation_history_unknown_task_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_validation_history_unknown_task")
        .expect("recorded unknown task");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": false, "found": false, "error": "Task #99 not found in project"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": "#99", "brief": true})]
    );
    assert!(bodies(&daemon, HISTORY_TOOL).is_empty(), "no history read");
}

/// Python prints `str(created_at)` (a space before the time), cuts feedback at 100 code
/// points, and shows an issue count only when there are issues.
#[tokio::test]
async fn validation_history_text_follows_python() {
    let long = "é".repeat(101);
    let exact = "f".repeat(100);
    let issue = json!({"type": "lint_error", "severity": "minor", "title": "x"});
    let daemon = MockDaemon::start("operator").await;
    enqueue(
        &daemon,
        history(
            TASK,
            json!([
                iteration(
                    1,
                    "invalid",
                    json!(long),
                    json!([issue, issue]),
                    "2026-01-02T03:04:05+00:00"
                ),
                iteration(
                    2,
                    "valid",
                    json!(exact),
                    json!([]),
                    "2026-01-03T00:00:00.120000+00:00"
                ),
                iteration(
                    3,
                    "error",
                    Value::Null,
                    json!([]),
                    "2026-01-04T00:00:00+00:00"
                ),
                iteration(
                    4,
                    "pending",
                    json!(""),
                    json!([]),
                    "2026-01-05T00:00:00+00:00"
                ),
            ]),
        ),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["validation-history", "#3"], &cwd).await;
    assert_eq!(
        output.stdout,
        format!(
            concat!(
                "Validation history for c2000000:\n",
                "\n  Iteration 1: invalid\n",
                "    Feedback: {cut}...\n",
                "    Issues: 2\n",
                "    Created: 2026-01-02 03:04:05+00:00\n",
                "\n  Iteration 2: valid\n",
                "    Feedback: {exact}\n",
                "    Created: 2026-01-03 00:00:00.120000+00:00\n",
                "\n  Iteration 3: error\n",
                "    Created: 2026-01-04 00:00:00+00:00\n",
                "\n  Iteration 4: pending\n",
                "    Created: 2026-01-05 00:00:00+00:00\n",
            ),
            cut = "é".repeat(100),
            exact = exact,
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
}

/// Python rebuilds each issue through `Issue.from_dict(...).to_dict()`: seven keys in its
/// order, defaults for absent ones, unknown keys dropped, non-ASCII escaped.
#[tokio::test]
async fn validation_history_json_normalizes_issues_as_python() {
    let daemon = MockDaemon::start("operator").await;
    enqueue(
        &daemon,
        history(
            TASK,
            json!([iteration(
                1,
                "invalid",
                json!("caf\u{e9}"),
                json!([
                    {"extra": 1, "title": "t\u{e9}", "severity": "blocker", "type": "security"},
                    {
                        "type": "test_failure", "severity": "major", "title": "u",
                        "location": "a.rs:1", "details": "d", "suggested_fix": "s",
                        "recurring_count": 2,
                    },
                ]),
                "2026-01-02T03:04:05+00:00",
            )]),
        ),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["validation-history", "#3", "--json"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "{\n",
            "  \"task_id\": \"c2000000-0000-4000-8000-000000000003\",\n",
            "  \"iterations\": [\n",
            "    {\n",
            "      \"iteration\": 1,\n",
            "      \"status\": \"invalid\",\n",
            "      \"feedback\": \"caf\\u00e9\",\n",
            "      \"issues\": [\n",
            "        {\n",
            "          \"type\": \"security\",\n",
            "          \"severity\": \"blocker\",\n",
            "          \"title\": \"t\\u00e9\",\n",
            "          \"location\": null,\n",
            "          \"details\": null,\n",
            "          \"suggested_fix\": null,\n",
            "          \"recurring_count\": 0\n",
            "        },\n",
            "        {\n",
            "          \"type\": \"test_failure\",\n",
            "          \"severity\": \"major\",\n",
            "          \"title\": \"u\",\n",
            "          \"location\": \"a.rs:1\",\n",
            "          \"details\": \"d\",\n",
            "          \"suggested_fix\": \"s\",\n",
            "          \"recurring_count\": 2\n",
            "        }\n",
            "      ],\n",
            "      \"created_at\": \"2026-01-02T03:04:05+00:00\"\n",
            "    }\n",
            "  ]\n",
            "}\n",
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
}

#[tokio::test]
async fn validation_history_escapes_text() {
    let daemon = MockDaemon::start("operator").await;
    enqueue(
        &daemon,
        history(
            TASK,
            json!([iteration(
                1,
                "in\u{1b}valid",
                json!("line one\n\u{1b}two"),
                json!([]),
                "2026-01-02T03:04:05+00:00",
            )]),
        ),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["validation-history", "#3"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Validation history for c2000000:\n",
            "\n  Iteration 1: in\\u{1b}valid\n",
            "    Feedback: line one\n\\u{1b}two\n",
            "    Created: 2026-01-02 03:04:05+00:00\n",
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
}

/// A reply Python could not have produced exits 3 with nothing on stdout.
#[tokio::test]
async fn validation_history_refuses_a_malformed_reply_without_stdout() {
    let good = |overrides: Value| {
        let mut row = iteration(
            1,
            "valid",
            Value::Null,
            json!([]),
            "2026-01-02T03:04:05+00:00",
        );
        for (key, value) in overrides.as_object().expect("overrides") {
            row[key] = value.clone();
        }
        history(TASK, json!([row]))
    };
    let issue = |overrides: Value| {
        let mut issue = json!({"type": "security", "severity": "minor", "title": "t"});
        for (key, value) in overrides.as_object().expect("overrides") {
            if value.is_null() {
                issue.as_object_mut().expect("issue").remove(key);
            } else {
                issue[key] = value.clone();
            }
        }
        good(json!({"issues": [issue]}))
    };
    let replies = vec![
        json!([]),
        json!({"result": {"task_id": TASK, "iterations": []}}),
        json!({"success": "yes", "result": {"task_id": TASK, "iterations": []}}),
        json!({"success": true, "result": []}),
        history("c2000000-0000-4000-8000-000000000004", json!([])),
        history("not-a-uuid", json!([])),
        json!({"success": true, "result": {"task_id": TASK, "iterations": {}}}),
        good(json!({"iteration": "1"})),
        good(json!({"iteration": 1.5})),
        good(json!({"status": null})),
        good(json!({"feedback": 3})),
        good(json!({"issues": "[]"})),
        good(json!({"issues": [1]})),
        good(json!({"created_at": null})),
        good(json!({"created_at": "2026-01-02 03:04:05"})),
        issue(json!({"type": "style"})),
        issue(json!({"severity": "huge"})),
        issue(json!({"type": null})),
        issue(json!({"title": null})),
    ];
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for (index, reply) in replies.into_iter().enumerate() {
        for arguments in [
            &["validation-history", "#3"][..],
            &["validation-history", "#3", "--json"],
        ] {
            enqueue(&daemon, reply.clone());
            let output = run(&daemon, arguments, &cwd).await;
            assert_eq!(
                (output.exit, output.stdout.as_str()),
                (3, ""),
                "reply {index} {arguments:?}"
            );
            assert!(!output.stderr.is_empty(), "reply {index} {arguments:?}");
        }
    }
}

#[tokio::test]
async fn validation_history_reports_a_refusal_escaped_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    enqueue(
        &daemon,
        json!({"success": false, "error": "history\u{1b} refused"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["validation-history", "#3", "--json"], &cwd).await;
    assert_eq!(output.stderr, "history\\u{1b} refused\n");
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
}

/// A 5xx body can quote backend output, so either read reports its status alone.
#[tokio::test]
async fn validation_history_reports_a_server_error_by_status_alone() {
    let secret = json!({"detail": "backend said s3cret"});
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 500, secret.clone());
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(TASK));
    daemon.enqueue("POST", HISTORY_TOOL, 500, secret);
    let cwd = project_dir();
    for _ in 0..2 {
        let output = run(&daemon, &["validation-history", "#3"], &cwd).await;
        assert_eq!(output.stdout, "");
        assert_eq!(output.exit, 1);
        assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
        assert!(!output.stderr.contains("s3cret"), "{}", output.stderr);
    }
    assert_eq!(bodies(&daemon, HISTORY_TOOL).len(), 1);
}

/// The prefix resolver is a read too, so its 5xx is reported by status alone.
#[tokio::test]
async fn validation_history_reports_a_prefix_resolver_error_by_status_alone() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        "/api/operator/tasks/resolve",
        500,
        json!({"detail": "backend said s3cret"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["validation-history", "c2000000"], &cwd).await;
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
    assert!(!output.stderr.contains("s3cret"), "{}", output.stderr);
    assert!(bodies(&daemon, TASK_TOOL).is_empty());
    assert!(bodies(&daemon, HISTORY_TOOL).is_empty());
}

#[tokio::test]
async fn validation_history_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for arguments in [
        &["validation-history", "--help"][..],
        &["validation-history", "#3", "--help"],
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(
            output.stdout,
            concat!(
                "Usage: gobby tasks validation-history [OPTIONS] TASK\n\n",
                "  View historical validation records for a task.\n\n",
                "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.\n\n",
                "Options:\n",
                "  --json  Output as JSON\n",
                "  --help  Show this message and exit.\n",
            ),
            "{arguments:?}"
        );
        assert_eq!(
            (output.exit, output.stderr.as_str()),
            (0, ""),
            "{arguments:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}

/// Captured from Python's Click parser with literal argv; none reaches the database.
#[tokio::test]
async fn validation_history_words_usage_errors_as_click_does() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let usage = |error: &str| format!("{USAGE}Error: {error}\n");
    let cases: Vec<(Vec<&str>, String)> = vec![
        (
            vec!["validation-history"],
            usage("Missing argument 'TASK'."),
        ),
        (
            vec!["validation-history", "--json"],
            usage("Missing argument 'TASK'."),
        ),
        (
            vec!["validation-history", "x1", "x2"],
            usage("Got unexpected extra argument (x2)"),
        ),
        (
            vec!["validation-history", "x1", "--bogus"],
            usage("No such option '--bogus'."),
        ),
        (
            vec!["validation-history", "x1", "-x"],
            usage("No such option '-x'."),
        ),
        (
            vec!["validation-history", "x1", "--json=x"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            vec!["validation-history", "x1", "--help=1"],
            "Error: Option '--help' does not take a value.\n".into(),
        ),
    ];
    for (arguments, stderr) in cases {
        let output = run(&daemon, &arguments, &cwd).await;
        assert_eq!(output.stderr, stderr, "{arguments:?}");
        assert_eq!(
            (output.exit, output.stdout.as_str()),
            (2, ""),
            "{arguments:?}"
        );
    }
    let escaped = run(&daemon, &["validation-history", "x1", "--b\u{1b}ad"], &cwd).await;
    assert_eq!(escaped.stderr, usage("No such option '--b\\u{1b}ad'."));
    assert!(daemon.requests().is_empty(), "usage errors send nothing");
}
