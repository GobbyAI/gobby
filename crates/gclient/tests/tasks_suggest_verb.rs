use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const READY_TOOL: &str = "/api/mcp/gobby-tasks/tools/list_ready_tasks";
const LIST_TOOL: &str = "/api/mcp/gobby-tasks/tools/list_tasks";
const TASK_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_task";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const USAGE: &str = concat!(
    "Usage: gobby tasks suggest [OPTIONS]\n",
    "Try 'gobby tasks suggest --help' for help.\n\n",
);
/// Keys the full `get_task` record adds after `Task.to_dict()` (`gtasks::detail::get_task`).
const DETAIL_KEYS: [&str; 4] = [
    "dependencies",
    "candidate_sent_at",
    "receipts",
    "attestations",
];

/// The recorded seed's ready tasks, in the order the ready queue returns them.
const EPIC: &str = "c2000000-0000-4000-8000-000000000001";
const BLOCKER: &str = "c2000000-0000-4000-8000-000000000003";
const STANDALONE: &str = "c2000000-0000-4000-8000-000000000006";
const STAMP: &str = "2026-01-01T00:00:00+00:00";
/// The text recording masks only the suggested task's id.
const TEXT_PLACEHOLDERS: [(&str, &str); 1] = [("@uuid:1@", BLOCKER)];
/// The JSON recording's placeholders and the real values the daemon sends in their place.
const JSON_PLACEHOLDERS: [(&str, &str); 5] = [
    ("@uuid:1@", PROJECT),
    ("@uuid:2@", BLOCKER),
    ("@uuid:3@", STANDALONE),
    ("@uuid:4@", EPIC),
    ("@ts:1@", STAMP),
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

/// One brief ready row (`gtasks::model::BRIEF`); it carries no description.
fn row(id: &str, title: &str, priority: Value, category: Value) -> Value {
    json!({
        "ref": "#1",
        "title": title,
        "state": {"name": "open", "is_claimed": false, "is_closed": false},
        "priority": priority,
        "task_type": "task",
        "parent_task_id": null,
        "created_at": STAMP,
        "updated_at": STAMP,
        "seq_num": 1,
        "path_cache": "1",
        "claimed_by_session_id": null,
        "category": category,
        "closed_at": null,
        "id": id,
    })
}

/// The per-tool route's success envelope (`rest_shapes::shape`).
fn listed(tasks: Vec<Value>) -> Value {
    json!({"success": true, "result": {"tasks": tasks.clone(), "count": tasks.len()}})
}

/// A children lookup: one open child, or none for a leaf.
fn children(parent: &str, open_child: bool) -> Value {
    let tasks = if open_child {
        vec![json!({"id": "c2000000-0000-4000-8000-0000000000aa", "parent_task_id": parent})]
    } else {
        Vec::new()
    };
    listed(tasks)
}

/// A full `get_task` reply: `Task.to_dict()` fields followed by the detail keys.
fn record(fields: Value) -> Value {
    let mut record = fields;
    let object = record.as_object_mut().expect("record object");
    object.insert(
        "dependencies".into(),
        json!({"blocked_by": [], "blocking": []}),
    );
    object.insert("candidate_sent_at".into(), Value::Null);
    object.insert("receipts".into(), json!([]));
    object.insert("attestations".into(), json!([]));
    json!({"success": true, "result": record})
}

/// The recorded seed's ready queue: the epic (one open child), the blocker, the standalone.
fn seed_rows() -> Vec<Value> {
    vec![
        row(EPIC, "Synthetic parent epic", json!(1), json!("code")),
        row(BLOCKER, "Synthetic blocker task", json!(2), json!("code")),
        row(
            STANDALONE,
            "Synthetic standalone task",
            json!(3),
            json!("code"),
        ),
    ]
}

/// The recorded `--json` suggestion, which is `Task.to_dict()`, as the full `get_task`
/// reply with real values in place of the placeholders.
fn seed_record() -> Value {
    let golden = CliGolden::load("cli_v2_tasks_suggest_json").expect("recorded suggest JSON");
    let stdout = JSON_PLACEHOLDERS
        .iter()
        .fold(golden.response.stdout.clone(), |text, (mask, real)| {
            text.replace(mask, real)
        });
    let recorded: Value = serde_json::from_str(&stdout).expect("recorded JSON");
    record(recorded["suggestion"].clone())
}

/// Queue the replies the seeded suggestion reads, in request order.
fn enqueue_seed(daemon: &MockDaemon) {
    daemon.enqueue("POST", READY_TOOL, 200, listed(seed_rows()));
    daemon.enqueue("POST", LIST_TOOL, 200, children(EPIC, true));
    daemon.enqueue("POST", LIST_TOOL, 200, children(BLOCKER, false));
    daemon.enqueue("POST", LIST_TOOL, 200, children(STANDALONE, false));
    daemon.enqueue("POST", TASK_TOOL, 200, seed_record());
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
            request.body.clone().expect("tool arguments")
        })
        .collect()
}

fn child_lookup(parent: &str) -> Value {
    json!({"parent_task_id": parent, "closed": false, "limit": 1, "all_projects": true})
}

fn mask(stdout: &str, placeholders: &[(&str, &str)]) -> String {
    placeholders
        .iter()
        .fold(stdout.to_owned(), |text, (mask, real)| {
            text.replace(real, mask)
        })
}

#[tokio::test]
async fn suggest_seeded_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_suggest_seeded").expect("recorded suggest text");
    let daemon = MockDaemon::start("operator").await;
    enqueue_seed(&daemon);
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &mask(&output.stdout, &TEXT_PLACEHOLDERS),
        &output.stderr,
    );
    assert_eq!(
        bodies(&daemon, READY_TOOL),
        [json!({"limit": 50, "all_projects": true})]
    );
    assert_eq!(
        bodies(&daemon, LIST_TOOL),
        [
            child_lookup(EPIC),
            child_lookup(BLOCKER),
            child_lookup(STANDALONE)
        ]
    );
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": BLOCKER, "brief": false})]
    );
    assert_eq!(daemon.requests().len(), 5, "no project lookup");
}

#[tokio::test]
async fn suggest_json_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_suggest_json").expect("recorded suggest JSON");
    let daemon = MockDaemon::start("operator").await;
    enqueue_seed(&daemon);
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &mask(&output.stdout, &JSON_PLACEHOLDERS),
        &output.stderr,
    );
    assert_eq!(
        bodies(&daemon, READY_TOOL),
        [json!({"limit": 50, "all_projects": true})]
    );
    assert_eq!(bodies(&daemon, LIST_TOOL).len(), 3);
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": BLOCKER, "brief": false})]
    );
    for key in DETAIL_KEYS {
        assert!(
            !output.stdout.contains(&format!("\"{key}\"")),
            "{key} leaked"
        );
    }
}

#[tokio::test]
async fn suggest_reports_no_ready_tasks_as_python() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", READY_TOOL, 200, listed(Vec::new()));
    daemon.enqueue("POST", READY_TOOL, 200, listed(Vec::new()));
    let cwd = project_dir();
    let text = run(&daemon, &["suggest"], &cwd).await;
    assert_eq!(text.stdout, "No ready tasks found.\n");
    assert_eq!((text.exit, text.stderr.as_str()), (0, ""));
    // Python's `json_dumps` without an indent: one line.
    let json = run(&daemon, &["suggest", "--json"], &cwd).await;
    assert_eq!(
        json.stdout,
        "{\"suggestion\": null, \"reason\": \"No ready tasks found\"}\n"
    );
    assert_eq!((json.exit, json.stderr.as_str()), (0, ""));
    assert_eq!(daemon.requests().len(), 2, "no children or record reads");
}

/// Python passes no project to either read, so suggest covers every project.
#[tokio::test]
async fn suggest_is_unscoped_and_sends_the_type_filter() {
    let daemon = MockDaemon::start("operator").await;
    for _ in 0..6 {
        daemon.enqueue("POST", READY_TOOL, 200, listed(Vec::new()));
    }
    let project = project_dir();
    let bare = bare_dir();
    let runs: [(&[&str], &TempDir); 6] = [
        (&["suggest"], &project),
        (&["suggest"], &bare),
        (&["suggest", "-t", "bug"], &project),
        (&["suggest", "-tbug"], &bare),
        (&["suggest", "--type", "bug"], &project),
        (&["suggest", "--type=bug", "--no-prefer-subtasks"], &project),
    ];
    for (arguments, cwd) in runs {
        let output = run(&daemon, arguments, cwd).await;
        assert_eq!(output.exit, 0, "{arguments:?}: {}", output.stderr);
        assert_eq!(output.stdout, "No ready tasks found.\n", "{arguments:?}");
    }
    let everywhere = json!({"limit": 50, "all_projects": true});
    let typed = json!({"limit": 50, "all_projects": true, "task_type": "bug"});
    assert_eq!(
        bodies(&daemon, READY_TOOL),
        [
            everywhere.clone(),
            everywhere,
            typed.clone(),
            typed.clone(),
            typed.clone(),
            typed
        ]
    );
    assert_eq!(daemon.requests().len(), 6, "no project lookup");
}

/// Python's sort is stable: equal scores keep ready-queue order. At most three alternatives.
#[tokio::test]
async fn suggest_keeps_ready_order_for_ties_and_caps_alternatives() {
    let ids: Vec<String> = (1..=5)
        .map(|n| format!("d1000000-0000-4000-8000-00000000000{n}"))
        .collect();
    let rows = vec![
        row(&ids[0], "First", json!(3), json!("code")),
        row(&ids[1], "Second", json!(2), Value::Null),
        row(&ids[2], "Third", json!(2), json!("code")),
        row(&ids[3], "Fourth", json!(2), json!("")),
        row(&ids[4], "Fifth", json!(3), json!("code")),
    ];
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", READY_TOOL, 200, listed(rows));
    for id in &ids {
        daemon.enqueue("POST", LIST_TOOL, 200, children(id, false));
    }
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        record(json!({"id": ids[2], "title": "Third"})),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["suggest", "--json"], &cwd).await;
    assert_eq!(
        output.stdout,
        format!(
            concat!(
                "{{\n  \"suggestion\": {{\n    \"id\": \"{}\",\n    \"title\": \"Third\"\n  }},\n",
                "  \"score\": 55,\n",
                "  \"reason\": \"Selected because: actionable leaf task, has category (code)\",\n",
                "  \"alternatives\": [\n",
                "    {{\n      \"task_id\": \"{}\",\n      \"title\": \"First\",\n      \"score\": 45\n    }},\n",
                "    {{\n      \"task_id\": \"{}\",\n      \"title\": \"Second\",\n      \"score\": 45\n    }},\n",
                "    {{\n      \"task_id\": \"{}\",\n      \"title\": \"Fourth\",\n      \"score\": 45\n    }}\n",
                "  ]\n}}\n",
            ),
            ids[2],
            ids[0],
            ids[1],
            ids[3],
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    assert_eq!(
        bodies(&daemon, LIST_TOOL),
        ids.iter().map(|id| child_lookup(id)).collect::<Vec<_>>(),
        "one children lookup per ready row, in ready order"
    );
}

/// `--no-prefer-subtasks` drops only the leaf bonus; the leaf reason stays.
#[tokio::test]
async fn suggest_scores_and_reasons_follow_python() {
    let epic = "e1000000-0000-4000-8000-000000000001";
    let leaf = "e1000000-0000-4000-8000-000000000002";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![
            row(epic, "Epic", json!(1), json!("code")),
            row(leaf, "Leaf", json!(2), json!("code")),
        ]),
    );
    daemon.enqueue("POST", LIST_TOOL, 200, children(epic, true));
    daemon.enqueue("POST", LIST_TOOL, 200, children(leaf, false));
    daemon.enqueue("POST", TASK_TOOL, 200, record(json!({"id": epic})));
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row(leaf, "Leaf", json!(3), Value::Null)]),
    );
    daemon.enqueue("POST", LIST_TOOL, 200, children(leaf, false));
    daemon.enqueue("POST", TASK_TOOL, 200, record(json!({"id": leaf})));
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row(epic, "Epic", json!(2), json!(""))]),
    );
    daemon.enqueue("POST", LIST_TOOL, 200, children(epic, true));
    daemon.enqueue("POST", TASK_TOOL, 200, record(json!({"id": epic})));
    let cwd = project_dir();
    let expected = [
        (
            &["suggest", "--no-prefer-subtasks", "--json"][..],
            format!(
                concat!(
                    "{{\n  \"suggestion\": {{\n    \"id\": \"{}\"\n  }},\n  \"score\": 40,\n",
                    "  \"reason\": \"Selected because: high priority, has category (code)\",\n",
                    "  \"alternatives\": [\n",
                    "    {{\n      \"task_id\": \"{}\",\n      \"title\": \"Leaf\",\n      \"score\": 30\n    }}\n",
                    "  ]\n}}\n",
                ),
                epic, leaf,
            ),
        ),
        (
            &["suggest", "--json", "--no-prefer-subtasks"][..],
            format!(
                concat!(
                    "{{\n  \"suggestion\": {{\n    \"id\": \"{}\"\n  }},\n  \"score\": 10,\n",
                    "  \"reason\": \"Selected because: actionable leaf task\",\n",
                    "  \"alternatives\": []\n}}\n",
                ),
                leaf,
            ),
        ),
        (
            &["suggest", "--json"][..],
            format!(
                concat!(
                    "{{\n  \"suggestion\": {{\n    \"id\": \"{}\"\n  }},\n  \"score\": 20,\n",
                    "  \"reason\": \"Selected because: best available option\",\n",
                    "  \"alternatives\": []\n}}\n",
                ),
                epic,
            ),
        ),
    ];
    for (arguments, stdout) in expected {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stdout, stdout, "{arguments:?}");
        assert_eq!(
            (output.exit, output.stderr.as_str()),
            (0, ""),
            "{arguments:?}"
        );
    }
}

/// Python cuts the description at 200 characters, titles at 50 and ids at 12, before
/// anything is escaped; every daemon string is escaped.
#[tokio::test]
async fn suggest_text_truncates_and_escapes_as_python() {
    let best = "f1000000-0000-4000-8000-000000000001";
    let second = "abcdef12-3456-4000-8000-000000000002";
    let long_title = format!("Alt\u{1b}{}", "t".repeat(60));
    let description = format!("line one\n\u{1b}{}", "é".repeat(200));
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![
            row(best, "Best\u{1b}", json!(1), json!("co\u{1b}de")),
            row(second, &long_title, json!(3), Value::Null),
        ]),
    );
    daemon.enqueue("POST", LIST_TOOL, 200, children(best, false));
    daemon.enqueue("POST", LIST_TOOL, 200, children(second, false));
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        record(json!({
            "id": best,
            "title": "Best\u{1b}",
            "state": {"name": "in_progress"},
            "priority": 1,
            "description": description,
            "category": "co\u{1b}de",
        })),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["suggest"], &cwd).await;
    let preview = format!("line one\n\\u{{1b}}{}...", "é".repeat(190));
    let alternative = format!("Alt\\u{{1b}}{}", "t".repeat(46));
    assert_eq!(
        output.stdout,
        format!(
            concat!(
                "Suggested next task:\n\n",
                "  {best}\n",
                "  Best\\u{{1b}}\n",
                "  Priority: 1 | State: in_progress\n\n",
                "  {preview}\n\n",
                "  Selected because: high priority, actionable leaf task, has category (co\\u{{1b}}de)\n\n",
                "Alternatives:\n",
                "  abcdef12-345: {alternative}\n",
            ),
            best = best,
            preview = preview,
            alternative = alternative,
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
}

#[tokio::test]
async fn suggest_description_preview_follows_python() {
    let id = "f2000000-0000-4000-8000-000000000001";
    let exact = "x".repeat(200);
    let daemon = MockDaemon::start("operator").await;
    for description in [json!(exact), json!(""), Value::Null] {
        daemon.enqueue(
            "POST",
            READY_TOOL,
            200,
            listed(vec![row(id, "Only", json!(2), Value::Null)]),
        );
        daemon.enqueue("POST", LIST_TOOL, 200, children(id, false));
        daemon.enqueue(
            "POST",
            TASK_TOOL,
            200,
            record(json!({
                "id": id, "title": "Only", "state": {"name": "open"}, "priority": 2,
                "description": description,
            })),
        );
    }
    let cwd = project_dir();
    let head = format!("Suggested next task:\n\n  {id}\n  Only\n  Priority: 2 | State: open\n");
    let tail = "\n  Selected because: actionable leaf task\n";
    for expected in [
        format!("{head}\n  {exact}\n{tail}"),
        format!("{head}{tail}"),
        format!("{head}{tail}"),
    ] {
        let output = run(&daemon, &["suggest"], &cwd).await;
        assert_eq!(output.stdout, expected);
        assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    }
}

/// A refused listing is `{"error", "tasks": [], "count": 0}`: never read it as empty.
#[tokio::test]
async fn suggest_reports_refused_reads_escaped_without_stdout() {
    let id = "c2000000-0000-4000-8000-000000000001";
    let refused = json!({
        "success": true,
        "result": {"error": "Project not found: x\u{1b}", "tasks": [], "count": 0},
    });
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", READY_TOOL, 200, refused.clone());
    daemon.enqueue("POST", READY_TOOL, 200, refused.clone());
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        json!({"success": false, "error": "ready\u{1b} failed"}),
    );
    for _ in 0..2 {
        daemon.enqueue(
            "POST",
            READY_TOOL,
            200,
            listed(vec![row(id, "T", json!(2), Value::Null)]),
        );
    }
    daemon.enqueue("POST", LIST_TOOL, 200, refused);
    daemon.enqueue(
        "POST",
        LIST_TOOL,
        200,
        json!({"success": false, "error": "children\u{1b} failed"}),
    );
    let cwd = project_dir();
    for (arguments, stderr) in [
        (&["suggest"][..], "Project not found: x\\u{1b}\n"),
        (&["suggest", "--json"][..], "Project not found: x\\u{1b}\n"),
        (&["suggest"][..], "ready\\u{1b} failed\n"),
        (&["suggest", "--json"][..], "Project not found: x\\u{1b}\n"),
        (&["suggest"][..], "children\\u{1b} failed\n"),
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.stderr, stderr, "{arguments:?}");
        assert_eq!(
            (output.exit, output.stdout.as_str()),
            (1, ""),
            "{arguments:?}"
        );
    }
    assert!(bodies(&daemon, TASK_TOOL).is_empty(), "no record read");
}

#[tokio::test]
async fn suggest_reports_a_missing_or_failed_record_without_stdout() {
    let id = "c2000000-0000-4000-8000-000000000001";
    let daemon = MockDaemon::start("operator").await;
    for reply in [
        json!({"success": true, "result": {"error": "Task not found", "found": false}}),
        json!({"success": false, "error": "lookup\u{1b} failed"}),
    ] {
        daemon.enqueue(
            "POST",
            READY_TOOL,
            200,
            listed(vec![row(id, "T", json!(2), Value::Null)]),
        );
        daemon.enqueue("POST", LIST_TOOL, 200, children(id, false));
        daemon.enqueue("POST", TASK_TOOL, 200, reply);
    }
    let cwd = project_dir();
    let missing = run(&daemon, &["suggest"], &cwd).await;
    assert_eq!((missing.exit, missing.stdout.as_str()), (1, ""));
    assert!(!missing.stderr.is_empty());
    let failed = run(&daemon, &["suggest", "--json"], &cwd).await;
    assert_eq!(failed.stderr, "lookup\\u{1b} failed\n");
    assert_eq!((failed.exit, failed.stdout.as_str()), (1, ""));
}

/// A wrong type anywhere, or a priority whose score overflows, exits 3 before any record read.
#[tokio::test]
async fn suggest_refuses_a_malformed_reply_without_stdout() {
    let id = "c2000000-0000-4000-8000-000000000001";
    let daemon = MockDaemon::start("operator").await;
    for result in [
        json!({"tasks": "nope", "count": 0}),
        json!([]),
        json!({"tasks": [row(id, "T", json!("high"), Value::Null)], "count": 1}),
        json!({"tasks": [row(id, "T", Value::Null, Value::Null)], "count": 1}),
        json!({"tasks": [row(id, "T", json!(2), json!(7))], "count": 1}),
        json!({"tasks": [row(id, "T", json!(i64::MAX), Value::Null)], "count": 1}),
    ] {
        daemon.enqueue(
            "POST",
            READY_TOOL,
            200,
            json!({"success": true, "result": result}),
        );
    }
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row(id, "T", json!(2), Value::Null)]),
    );
    daemon.enqueue(
        "POST",
        LIST_TOOL,
        200,
        json!({"success": true, "result": {"tasks": "nope", "count": 0}}),
    );
    let cwd = project_dir();
    for case in 0..7 {
        let output = run(&daemon, &["suggest", "--json"], &cwd).await;
        assert_eq!(output.exit, 3, "case {case}: {}", output.stderr);
        assert_eq!(output.stdout, "", "case {case}");
        assert!(!output.stderr.is_empty(), "case {case}");
    }
    assert_eq!(
        bodies(&daemon, LIST_TOOL),
        [child_lookup(id)],
        "no children read for a malformed row"
    );
    assert!(bodies(&daemon, TASK_TOOL).is_empty(), "no record read");
}

/// Only an explicit `success: false` is a refusal (exit 1); any other envelope exits 3.
#[tokio::test]
async fn suggest_refuses_a_malformed_envelope_without_stdout() {
    let id = "c2000000-0000-4000-8000-000000000001";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", READY_TOOL, 200, json!([]));
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        json!({"result": {"tasks": [], "count": 0}}),
    );
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        json!({"success": "yes", "result": {"tasks": [], "count": 0}}),
    );
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row(id, "T", json!(2), Value::Null)]),
    );
    daemon.enqueue(
        "POST",
        LIST_TOOL,
        200,
        json!({"result": {"tasks": [], "count": 0}}),
    );
    let cwd = project_dir();
    for case in 0..4 {
        let output = run(&daemon, &["suggest"], &cwd).await;
        assert_eq!(output.exit, 3, "case {case}: {}", output.stderr);
        assert_eq!(output.stdout, "", "case {case}");
        assert!(!output.stderr.is_empty(), "case {case}");
    }
    assert_eq!(bodies(&daemon, LIST_TOOL), [child_lookup(id)]);
    assert!(bodies(&daemon, TASK_TOOL).is_empty(), "no record read");
}

/// Every read names a UUID from the ready queue; the queue holds at most 50 rows; the
/// record must be the task asked for.
#[tokio::test]
async fn suggest_bounds_its_reads() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row("../tasks?x", "Odd", json!(2), Value::Null)]),
    );
    let many: Vec<Value> = (0..51)
        .map(|n| {
            let id = format!("a1000000-0000-4000-8000-{n:012}");
            row(&id, "Many", json!(2), Value::Null)
        })
        .collect();
    daemon.enqueue("POST", READY_TOOL, 200, listed(many));
    daemon.enqueue(
        "POST",
        READY_TOOL,
        200,
        listed(vec![row(BLOCKER, "T", json!(2), Value::Null)]),
    );
    daemon.enqueue("POST", LIST_TOOL, 200, children(BLOCKER, false));
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        record(json!({"id": EPIC, "title": "Other"})),
    );
    let cwd = project_dir();
    for arguments in [
        &["suggest"][..],
        &["suggest", "--json"],
        &["suggest", "--json"],
    ] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(output.exit, 3, "{arguments:?}: {}", output.stderr);
        assert_eq!(output.stdout, "", "{arguments:?}");
        assert!(!output.stderr.is_empty(), "{arguments:?}");
    }
    assert_eq!(
        bodies(&daemon, LIST_TOOL),
        [child_lookup(BLOCKER)],
        "no children read for a bad id or past 50 rows"
    );
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": BLOCKER, "brief": false})]
    );
}

#[tokio::test]
async fn suggest_reports_a_server_error_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", READY_TOOL, 500, json!({"detail": "boom"}));
    let cwd = project_dir();
    let output = run(&daemon, &["suggest", "--json"], &cwd).await;
    assert_eq!(bodies(&daemon, READY_TOOL).len(), 1, "one ready request");
    assert_eq!(output.stdout, "");
    assert_ne!(output.exit, 0);
    assert!(!output.stderr.is_empty());
}

#[tokio::test]
async fn suggest_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let output = run(&daemon, &["suggest", "--help"], &cwd).await;
    assert_eq!(
        output.stdout,
        concat!(
            "Usage: gobby tasks suggest [OPTIONS]\n\n",
            "  Suggest the next task to work on based on priority and readiness.\n\n",
            "Options:\n",
            "  -t, --type TEXT       Filter by task type\n",
            "  --no-prefer-subtasks  Don't prefer leaf tasks over parents\n",
            "  --json                Output as JSON\n",
            "  --help                Show this message and exit.\n",
        )
    );
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    assert!(daemon.requests().is_empty());
}

/// Captured from Python's Click parser with literal argv; none reaches the database.
#[tokio::test]
async fn suggest_words_usage_errors_as_click_does() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let usage = |error: &str| format!("{USAGE}Error: {error}\n");
    let cases: Vec<(Vec<&str>, String)> = vec![
        (
            vec!["suggest", "-t"],
            "Error: Option '-t' requires an argument.\n".into(),
        ),
        (
            vec!["suggest", "--type"],
            "Error: Option '--type' requires an argument.\n".into(),
        ),
        (
            vec!["suggest", "--json=1"],
            "Error: Option '--json' does not take a value.\n".into(),
        ),
        (
            vec!["suggest", "--no-prefer-subtasks=1"],
            "Error: Option '--no-prefer-subtasks' does not take a value.\n".into(),
        ),
        (
            vec!["suggest", "--help=1"],
            "Error: Option '--help' does not take a value.\n".into(),
        ),
        (
            vec!["suggest", "x"],
            usage("Got unexpected extra argument (x)"),
        ),
        (
            vec!["suggest", "--bogus"],
            usage("No such option '--bogus'."),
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
    let escaped = run(&daemon, &["suggest", "--b\u{1b}ad"], &cwd).await;
    assert_eq!(escaped.stderr, usage("No such option '--b\\u{1b}ad'."));
    assert!(daemon.requests().is_empty(), "usage errors send nothing");
}
