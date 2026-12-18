use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const SEARCH_TOOL: &str = "/api/mcp/gobby-tasks/tools/search_tasks";
const TASK_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_task";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const USAGE: &str = concat!(
    "Usage: gobby tasks search [OPTIONS] QUERY\n",
    "Try 'gobby tasks search --help' for help.\n\n",
);
/// Keys the full `get_task` record adds after `Task.to_dict()` (`gtasks::detail::get_task`).
const DETAIL_KEYS: [&str; 4] = [
    "dependencies",
    "candidate_sent_at",
    "receipts",
    "attestations",
];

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

fn bare_dir() -> TempDir {
    tempfile::tempdir().expect("isolated cwd without a project")
}

/// One native search hit: the discovery card plus score and preview
/// (`gtasks::mcp::tools::search_tasks`).
fn hit(seq: Option<i64>, id: &str, title: &str, state: &str, priority: i64, score: f64) -> Value {
    json!({
        "ref": seq.map_or_else(|| id[..8].to_owned(), |seq| format!("#{seq}")),
        "id": id,
        "seq_num": seq,
        "title": title,
        "task_type": "task",
        "category": "code",
        "priority": priority,
        "path_cache": seq.map(|seq| seq.to_string()),
        "updated_at": "2026-01-01T00:00:00+00:00",
        "state": {"name": state, "is_claimed": false, "is_closed": state == "closed"},
        "score": score,
        "match_preview": null,
    })
}

/// The per-tool route's success envelope (`rest_shapes::shape`).
fn found(query: &str, tasks: Vec<Value>) -> Value {
    json!({
        "success": true,
        "result": {"tasks": tasks.clone(), "count": tasks.len(), "query": query},
    })
}

/// The recorded seed's six tasks, as the native search returns them for "Synthetic".
fn synthetic_hits() -> Vec<Value> {
    [
        (1, "Synthetic parent epic", "open", 1),
        (2, "Synthetic child task", "blocked", 2),
        (3, "Synthetic blocker task", "open", 2),
        (4, "Synthetic closed task", "closed", 3),
        (5, "Synthetic escalated task", "escalated", 2),
        (6, "Synthetic standalone task", "open", 3),
    ]
    .into_iter()
    .map(|(seq, title, state, priority)| {
        let id = format!("c2000000-0000-4000-8000-00000000000{seq}");
        hit(Some(seq), &id, title, state, priority, 1.0)
    })
    .collect()
}

/// The recorded seed's blocker task and the timestamp standing in for `@ts:1@`.
const BLOCKER: &str = "c2000000-0000-4000-8000-000000000003";
const STAMP: &str = "2026-01-01T00:00:00+00:00";
/// The recording's placeholders and the real values the daemon sends in their place.
const PLACEHOLDERS: [(&str, &str); 3] = [
    ("@uuid:1@", PROJECT),
    ("@uuid:2@", BLOCKER),
    ("@ts:1@", STAMP),
];

/// The recorded `--json` task without its score, which is `Task.to_dict()`, followed by
/// the keys the full `get_task` record appends. Placeholders become real values.
fn full_record(golden: &CliGolden) -> Value {
    let stdout = PLACEHOLDERS
        .iter()
        .fold(golden.response.stdout.clone(), |text, (mask, real)| {
            text.replace(mask, real)
        });
    let recorded: Value = serde_json::from_str(&stdout).expect("recorded JSON");
    let mut task = recorded["tasks"][0].clone();
    let fields = task.as_object_mut().expect("recorded task object");
    fields.shift_remove("score");
    fields.insert(
        "dependencies".into(),
        json!({"blocked_by": [], "blocking": []}),
    );
    fields.insert("candidate_sent_at".into(), Value::Null);
    fields.insert("receipts".into(), json!([]));
    fields.insert("attestations".into(), json!([]));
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

fn golden_arguments(golden: &CliGolden) -> Vec<&str> {
    golden.invocation.argv[1..]
        .iter()
        .map(String::as_str)
        .collect()
}

fn search_bodies(daemon: &MockDaemon) -> Vec<Value> {
    daemon
        .requests()
        .iter()
        .filter(|request| request.target == SEARCH_TOOL)
        .map(|request| {
            assert_eq!(request.method, "POST");
            request.body.clone().expect("search arguments")
        })
        .collect()
}

fn task_bodies(daemon: &MockDaemon) -> Vec<Value> {
    daemon
        .requests()
        .iter()
        .filter(|request| request.target == TASK_TOOL)
        .map(|request| request.body.clone().expect("task arguments"))
        .collect()
}

#[tokio::test]
async fn search_keyword_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_search_keyword").expect("recorded search text");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found("Synthetic", synthetic_hits()),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(
        search_bodies(&daemon),
        [json!({"query": "Synthetic", "limit": 20, "min_score": 0.0, "project": PROJECT})]
    );
    assert_eq!(daemon.requests().len(), 1, "text needs no full records");
}

#[tokio::test]
async fn search_json_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_search_json").expect("recorded search JSON");
    let record = full_record(&golden);
    let id = record["id"].as_str().expect("recorded id").to_owned();
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found(
            "blocker",
            vec![hit(Some(3), &id, "Synthetic blocker task", "open", 2, 1.0)],
        ),
    );
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": true, "result": record}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    let masked = PLACEHOLDERS
        .iter()
        .fold(output.stdout.clone(), |text, (mask, real)| {
            text.replace(real, mask)
        });
    golden.assert_output(output.exit, &masked, &output.stderr);
    assert_eq!(
        search_bodies(&daemon),
        [json!({"query": "blocker", "limit": 20, "min_score": 0.0, "project": PROJECT})]
    );
    assert_eq!(id, BLOCKER);
    assert_eq!(
        task_bodies(&daemon),
        [json!({"task_id": id, "brief": false})]
    );
    for key in DETAIL_KEYS {
        assert!(
            !output.stdout.contains(&format!("\"{key}\"")),
            "{key} leaked"
        );
    }
}

#[tokio::test]
async fn search_refuses_an_empty_query_as_recorded() {
    let golden = CliGolden::load("cli_v2_tasks_search_empty_query").expect("recorded empty query");
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let blank = run(&daemon, &["search", " \t ", "--json"], &cwd).await;
    assert_eq!(blank.stderr, "Error: Query cannot be empty.\n");
    assert_eq!((blank.exit, blank.stdout.as_str()), (0, ""));
    assert!(daemon.requests().is_empty(), "no request for a blank query");
}

#[tokio::test]
async fn search_strips_the_query_it_sends_and_echoes_it_as_typed() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", SEARCH_TOOL, 200, found("none", Vec::new()));
    daemon.enqueue("POST", SEARCH_TOOL, 200, found("none", Vec::new()));
    let cwd = project_dir();
    let text = run(&daemon, &["search", " none "], &cwd).await;
    assert_eq!(text.stdout, "No tasks found matching ' none '.\n");
    assert_eq!(text.exit, 0, "{}", text.stderr);
    let json = run(&daemon, &["search", " none ", "--json"], &cwd).await;
    assert_eq!(
        json.stdout,
        "{\n  \"query\": \"none\",\n  \"count\": 0,\n  \"tasks\": []\n}\n"
    );
    assert_eq!(json.exit, 0, "{}", json.stderr);
    let bodies = search_bodies(&daemon);
    assert_eq!(bodies.len(), 2);
    assert!(bodies.iter().all(|body| body["query"] == "none"));
}

#[tokio::test]
async fn search_sends_every_filter() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", SEARCH_TOOL, 200, found("auth", Vec::new()));
    daemon.enqueue("POST", SEARCH_TOOL, 200, found("auth", Vec::new()));
    let cwd = project_dir();
    let short = [
        "search",
        "auth",
        "-t",
        "bug",
        "-p",
        "1",
        "-n",
        "5",
        "--min-score",
        "0.25",
    ];
    let output = run(&daemon, &short, &cwd).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let long = [
        "search",
        "--type=bug",
        "--priority=1",
        "--limit=5",
        "--min-score=0.25",
        "auth",
    ];
    let output = run(&daemon, &long, &cwd).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let expected = json!({
        "query": "auth", "task_type": "bug", "priority": 1, "limit": 5,
        "min_score": 0.25, "project": PROJECT,
    });
    assert_eq!(search_bodies(&daemon), [expected.clone(), expected]);
}

#[tokio::test]
async fn search_all_projects_and_projectless_search_every_project() {
    let daemon = MockDaemon::start("operator").await;
    for _ in 0..3 {
        daemon.enqueue("POST", SEARCH_TOOL, 200, found("auth", Vec::new()));
    }
    let project = project_dir();
    let bare = bare_dir();
    for (arguments, cwd) in [
        (&["search", "auth", "-a"][..], &project),
        (
            &["search", "auth", "--all-projects", "--project", "ignored"][..],
            &project,
        ),
        (&["search", "auth"][..], &bare),
    ] {
        let output = run(&daemon, arguments, cwd).await;
        assert_eq!(output.exit, 0, "{arguments:?}: {}", output.stderr);
    }
    let everywhere = json!({"query": "auth", "limit": 20, "min_score": 0.0, "all_projects": true});
    assert_eq!(
        search_bodies(&daemon),
        [everywhere.clone(), everywhere.clone(), everywhere]
    );
    assert_eq!(daemon.requests().len(), 3, "no project lookup for -a");
}

#[tokio::test]
async fn search_text_columns_follow_python() {
    let long_title = "A title that runs well past the forty-five character column";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found(
            "q",
            vec![
                hit(
                    Some(123456),
                    "c2000000-0000-4000-8000-000000000001",
                    long_title,
                    "in_progress",
                    0,
                    0.12345,
                ),
                hit(
                    None,
                    "abcdef12-0000-4000-8000-000000000002",
                    "Bad\u{1b}[31m title",
                    "needs_human",
                    4,
                    0.5,
                ),
            ],
        ),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["search", "q\u{1b}"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Found 2 task(s) matching 'q\\u{1b}':\n\n",
            "#      Score   State        Pri  Title\n",
            "----------------------------------------------------------------------\n",
            "#123456 0.123   in_progress       A title that runs well past the forty-five ch\n",
            "abcdef12 0.500   needs_human  4    Bad\\u{1b}[31m title\n",
        )
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
}

#[tokio::test]
async fn search_json_skips_a_hit_deleted_before_its_record_is_read() {
    let daemon = MockDaemon::start("operator").await;
    let first = "c2000000-0000-4000-8000-000000000001";
    let second = "c2000000-0000-4000-8000-000000000002";
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found(
            "q",
            vec![
                hit(Some(1), first, "Gone", "open", 2, 0.9),
                hit(Some(2), second, "Kept", "open", 2, 0.8),
            ],
        ),
    );
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": true, "result": {"error": "Task not found", "found": false}}),
    );
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": true, "result": {"id": second, "title": "Kept", "receipts": []}}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["search", "q", "--json"], &cwd).await;
    assert_eq!(
        output.stdout,
        format!(
            "{{\n  \"query\": \"q\",\n  \"count\": 1,\n  \"tasks\": [\n    {{\n      \"id\": \"{second}\",\n      \"title\": \"Kept\",\n      \"score\": 0.8\n    }}\n  ]\n}}\n"
        )
    );
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        task_bodies(&daemon),
        [
            json!({"task_id": first, "brief": false}),
            json!({"task_id": second, "brief": false}),
        ]
    );
}

#[tokio::test]
async fn search_reports_tool_failures_escaped_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    let refusal = json!({"success": false, "error": "Project not found: x\u{1b}[31m"});
    daemon.enqueue("POST", SEARCH_TOOL, 200, refusal.clone());
    daemon.enqueue("POST", SEARCH_TOOL, 200, refusal);
    let syntax = json!({
        "success": true,
        "result": {
            "error": "bad query\u{1b}", "error_code": "SEARCH_QUERY_SYNTAX_ERROR",
            "tasks": [], "count": 0, "query": "q",
        },
    });
    daemon.enqueue("POST", SEARCH_TOOL, 200, syntax.clone());
    daemon.enqueue("POST", SEARCH_TOOL, 200, syntax);
    let cwd = project_dir();
    for (arguments, stderr) in [
        (&["search", "q"][..], "Project not found: x\\u{1b}[31m\n"),
        (
            &["search", "q", "--json"][..],
            "Project not found: x\\u{1b}[31m\n",
        ),
        (&["search", "q"][..], "bad query\\u{1b}\n"),
        (&["search", "q", "--json"][..], "bad query\\u{1b}\n"),
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, stderr, "{arguments:?}");
        assert_eq!(
            (output.exit, output.stdout.as_str()),
            (1, ""),
            "{arguments:?}"
        );
    }
}

#[tokio::test]
async fn search_reports_a_failed_record_read_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found(
            "q",
            vec![hit(
                Some(1),
                "c2000000-0000-4000-8000-000000000001",
                "T",
                "open",
                2,
                1.0,
            )],
        ),
    );
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": false, "error": "lookup\u{1b} failed"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["search", "q", "--json"], &cwd).await;
    assert_eq!(output.stderr, "lookup\\u{1b} failed\n");
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
}

#[tokio::test]
async fn search_refuses_a_malformed_reply_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    for result in [
        json!({"tasks": "nope", "count": 0, "query": "q"}),
        json!({"tasks": [{"id": 7, "score": 1.0}], "count": 1, "query": "q"}),
        json!({"tasks": [{"id": "c2000000-0000-4000-8000-000000000001", "score": "high"}]}),
        json!([]),
    ] {
        daemon.enqueue(
            "POST",
            SEARCH_TOOL,
            200,
            json!({"success": true, "result": result}),
        );
    }
    let cwd = project_dir();
    for _ in 0..4 {
        let output = run(&daemon, &["search", "q"], &cwd).await;
        assert_eq!(output.exit, 3, "{}", output.stderr);
        assert_eq!(output.stdout, "");
        assert!(!output.stderr.is_empty());
    }
}

/// Each record read names a UUID from a hit, and the record must be that task.
#[tokio::test]
async fn search_json_refuses_a_bad_hit_id_or_a_mismatched_record() {
    let other = "c2000000-0000-4000-8000-000000000009";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found("q", vec![hit(None, "../tasks?x", "Odd", "open", 2, 1.0)]),
    );
    daemon.enqueue(
        "POST",
        SEARCH_TOOL,
        200,
        found("q", vec![hit(Some(3), BLOCKER, "T", "open", 2, 1.0)]),
    );
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": true, "result": {"id": other, "title": "Other"}}),
    );
    let cwd = project_dir();
    for _ in 0..2 {
        let output = run(&daemon, &["search", "q", "--json"], &cwd).await;
        assert_eq!(output.exit, 3, "{}", output.stderr);
        assert_eq!(output.stdout, "");
        assert!(!output.stderr.is_empty());
    }
    assert_eq!(
        task_bodies(&daemon),
        [json!({"task_id": BLOCKER, "brief": false})],
        "no record read for a hit id that is not a UUID"
    );
}

#[tokio::test]
async fn search_refuses_a_reply_longer_than_the_limit() {
    let daemon = MockDaemon::start("operator").await;
    for _ in 0..2 {
        daemon.enqueue("POST", SEARCH_TOOL, 200, found("q", synthetic_hits()));
    }
    let cwd = project_dir();
    for arguments in [
        &["search", "q", "-n", "1"][..],
        &["search", "q", "-n", "1", "--json"],
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.exit, 3, "{}", output.stderr);
        assert_eq!(output.stdout, "");
        assert!(!output.stderr.is_empty());
    }
    assert_eq!(search_bodies(&daemon).len(), 2, "one search request each");
    assert!(
        task_bodies(&daemon).is_empty(),
        "no record read past the limit"
    );
}

#[tokio::test]
async fn search_reports_a_server_error_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", SEARCH_TOOL, 500, json!({"detail": "boom"}));
    let cwd = project_dir();
    let output = run(&daemon, &["search", "q", "--json"], &cwd).await;
    assert_eq!(search_bodies(&daemon).len(), 1, "one search request");
    assert_eq!(output.stdout, "");
    assert_ne!(output.exit, 0);
    assert!(!output.stderr.is_empty());
}

#[tokio::test]
async fn search_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &["search", "--help"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Usage: gobby tasks search [OPTIONS] QUERY\n\n",
            "  Search tasks using keyword search.\n\n",
            "  QUERY is the natural language search query.\n\n",
            "  Examples:\n\n",
            "      gobby tasks search \"authentication\"\n\n",
            "      gobby tasks search \"refactor\" --type bug --limit 10\n\n",
            "Options:\n",
            "  -t, --type TEXT         Filter by task type (task, bug, feature, epic)\n",
            "  -p, --priority INTEGER  Filter by priority (1=High, 2=Medium, 3=Low)\n",
            "  --project TEXT          Filter by project (name or UUID). Default: current\n",
            "                          project.\n",
            "  -a, --all-projects      Search all projects instead of just the current\n",
            "                          project\n",
            "  -n, --limit INTEGER     Maximum number of results (default: 20)\n",
            "  --min-score FLOAT       Minimum similarity score threshold (0.0-1.0)\n",
            "  --json                  Output as JSON\n",
            "  --help                  Show this message and exit.\n",
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    assert!(daemon.requests().is_empty());
}

/// Captured from Python's Click parser with literal argv; none reaches the database.
#[tokio::test]
async fn search_words_usage_errors_as_click_does() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let usage = |error: &str| format!("{USAGE}Error: {error}\n");
    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec!["search"], usage("Missing argument 'QUERY'.")),
        (
            vec!["search", "x", "--bogus"],
            usage("No such option '--bogus'."),
        ),
        (
            vec!["search", "x", "-p"],
            "Error: Option '-p' requires an argument.\n".into(),
        ),
        (
            vec!["search", "x", "-p", "abc"],
            usage("Invalid value for '--priority' / '-p': 'abc' is not a valid integer."),
        ),
        (
            vec!["search", "x", "-n", "abc"],
            usage("Invalid value for '--limit' / '-n': 'abc' is not a valid integer."),
        ),
        (
            vec!["search", "x", "--min-score", "abc"],
            usage("Invalid value for '--min-score': 'abc' is not a valid float."),
        ),
        (
            vec!["search", "x", "--json=1"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            vec!["search", "x", "y"],
            usage("Got unexpected extra argument (y)"),
        ),
        (
            vec!["search", "x", "--type"],
            "Error: Option '--type' requires an argument.\n".into(),
        ),
        (
            vec!["search", "x", "--all-projects=1"],
            "Error: Option '--all-projects' does not take a value.\n".into(),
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
    let escaped = run(&daemon, &["search", "x", "--b\u{1b}ad"], &cwd).await;
    assert_eq!(escaped.stderr, usage("No such option '--b\\u{1b}ad'."));
    assert!(daemon.requests().is_empty(), "usage errors send nothing");
}
