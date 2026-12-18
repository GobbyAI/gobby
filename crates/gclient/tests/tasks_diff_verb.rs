use serde_json::{json, Value};
use tempfile::TempDir;

use super::run_recorded;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const TASK_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_task";
const DIFF_TOOL: &str = "/api/mcp/gobby-tasks/tools/get_task_diff";
const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
/// The recorded seed's task with one linked commit.
const LINKED: &str = "c2000000-0000-4000-8000-000000000004";
/// The recorded seed's task with no linked commit.
const UNLINKED: &str = "c2000000-0000-4000-8000-000000000003";
const USAGE: &str = concat!(
    "Usage: gobby tasks diff [OPTIONS] TASK\n",
    "Try 'gobby tasks diff --help' for help.\n\n",
);
/// The recorded linked diff as git prints it; `click.echo` adds the final newline.
const README_PATCH: &str = concat!(
    "diff --git a/README.md b/README.md\n",
    "new file mode 100644\n",
    "index 0000000..389bb04\n",
    "--- /dev/null\n",
    "+++ b/README.md\n",
    "@@ -0,0 +1 @@\n",
    "+# CLI fixture repository\n",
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
            "ref": "#4",
            "title": "Synthetic linked task",
            "state": {"name": "open", "is_claimed": false, "is_closed": false},
        },
    })
}

/// One native diff page (`gtasks::diff::views::PageParts::build`) in the route's envelope.
fn page(content: Value, byte_start: i64, byte_end: i64, total: i64, counts: (i64, i64)) -> Value {
    let (commits, manifest) = counts;
    json!({
        "success": true,
        "result": {
            "content": content,
            "byte_start": byte_start,
            "byte_end": byte_end,
            "total_bytes": total,
            "complete": byte_end >= total,
            "commits": {
                "items": [], "cursor_offset": 0, "cursor_limit": 100,
                "cursor_end": commits, "total": commits, "complete": true,
            },
            "manifest": {
                "items": [], "cursor_offset": 0, "cursor_limit": 200,
                "cursor_end": manifest, "total": manifest, "complete": true,
            },
            "snapshot_hash": format!("snap-{byte_start}"),
            "view_hash": format!("view-{byte_start}"),
        },
    })
}

fn text(value: &str) -> Value {
    json!({"encoding": "utf-8", "text": value})
}

/// The first request's arguments, as Python's `collect_task_diff_text` sends them.
fn first_request(task: &str, uncommitted: bool) -> Value {
    json!({
        "task_id": task,
        "include_uncommitted": uncommitted,
        "offset_bytes": 0,
        "limit_bytes": 30000,
        "commits_limit": 100,
        "manifest_limit": 200,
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
async fn diff_linked_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_diff_linked").expect("recorded linked diff");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    let total = i64::try_from(README_PATCH.len()).expect("patch length");
    daemon.enqueue(
        "POST",
        DIFF_TOOL,
        200,
        page(text(README_PATCH), 0, total, total, (1, 1)),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": LINKED, "brief": true})]
    );
    assert_eq!(bodies(&daemon, DIFF_TOOL), [first_request(LINKED, false)]);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn diff_none_linked_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_diff_none_linked").expect("recorded unlinked diff");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(UNLINKED));
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text(""), 0, 0, 0, (0, 0)));
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(UNLINKED, "@uuid:1@"),
        &output.stderr,
    );
    assert_eq!(bodies(&daemon, DIFF_TOOL), [first_request(UNLINKED, false)]);
}

#[tokio::test]
async fn diff_stats_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_diff_stats").expect("recorded diff stats");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    let total = i64::try_from(README_PATCH.len()).expect("patch length");
    daemon.enqueue(
        "POST",
        DIFF_TOOL,
        200,
        page(text(README_PATCH), 0, total, total, (1, 1)),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(LINKED, "@uuid:1@"),
        &output.stderr,
    );
    assert_eq!(bodies(&daemon, DIFF_TOOL), [first_request(LINKED, false)]);
}

/// Python's `resolve_task_id` reports an unknown task on stderr and `diff` exits 1.
#[tokio::test]
async fn diff_unknown_task_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v2_tasks_diff_unknown_task").expect("recorded unknown task");
    let unknown = "c2000000-0000-4000-8000-0000000000ff";
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        TASK_TOOL,
        200,
        json!({"success": false, "found": false, "error": "Task not found"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &golden_arguments(&golden), &cwd).await;
    golden.assert_output(
        output.exit,
        &output.stdout,
        &output.stderr.replace(unknown, "@uuid:1@"),
    );
    assert!(bodies(&daemon, DIFF_TOOL).is_empty(), "no diff read");
}

/// Pages join as bytes before one lossy decode; later pages carry the offset and both
/// hashes and ask for no commits or manifest. The patch prints raw.
#[tokio::test]
async fn diff_pages_until_complete_and_prints_the_joined_bytes_raw() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    // Page one is `+ ESC [ m 0xC3` and page two `0xA9 \n 0xFF \n`: the split "é" joins,
    // the lone 0xFF becomes U+FFFD, and the escape byte stays raw.
    daemon.enqueue(
        "POST",
        DIFF_TOOL,
        200,
        page(
            json!({"encoding": "base64", "data": "KxtbbcM="}),
            0,
            5,
            10,
            (1, 1),
        ),
    );
    daemon.enqueue(
        "POST",
        DIFF_TOOL,
        200,
        page(
            json!({"encoding": "base64", "data": "qQr/Cg=="}),
            5,
            9,
            10,
            (0, 0),
        ),
    );
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text("z"), 9, 10, 10, (0, 0)));
    let cwd = project_dir();
    let output = run(&daemon, &["diff", "-u", "#4"], &cwd).await;
    assert_eq!(output.stdout, "+\u{1b}[mé\n\u{fffd}\nz\n");
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    // Each request carries the previous page's hashes, as Python reassigns them per page.
    let follow = |offset: i64, previous: i64| {
        json!({
            "task_id": LINKED,
            "include_uncommitted": true,
            "offset_bytes": offset,
            "limit_bytes": 30000,
            "commits_limit": 0,
            "manifest_limit": 0,
            "snapshot_hash": format!("snap-{previous}"),
            "view_hash": format!("view-{previous}"),
        })
    };
    assert_eq!(
        bodies(&daemon, DIFF_TOOL),
        [first_request(LINKED, true), follow(5, 0), follow(9, 5)]
    );
    assert_eq!(
        bodies(&daemon, TASK_TOOL),
        [json!({"task_id": "#4", "brief": true})]
    );
}

#[tokio::test]
async fn diff_reports_an_empty_diff_and_uncommitted_stats_as_python_does() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text(""), 0, 0, 0, (2, 0)));
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text(""), 0, 0, 0, (2, 3)));
    let cwd = project_dir();
    let empty = run(&daemon, &["diff", LINKED], &cwd).await;
    assert_eq!(empty.stdout, "No changes in diff (empty diff)\n");
    assert_eq!((empty.exit, empty.stderr.as_str()), (0, ""));
    let stats = run(&daemon, &["diff", "--stats", "--uncommitted", LINKED], &cwd).await;
    assert_eq!(
        stats.stdout,
        format!(
            "Task: {LINKED}\nCommits: 2\nManifest entries: 3\nIncluded uncommitted changes: True\n"
        )
    );
    assert_eq!((stats.exit, stats.stderr.as_str()), (0, ""));
    assert_eq!(
        bodies(&daemon, DIFF_TOOL),
        [first_request(LINKED, false), first_request(LINKED, true)]
    );
}

/// A page that does not advance stops paging, as Python's `paging_stalled` does.
#[tokio::test]
async fn diff_refuses_a_page_without_byte_progress_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text("ab"), 0, 2, 9, (1, 1)));
    daemon.enqueue("POST", DIFF_TOOL, 200, page(text(""), 2, 2, 9, (0, 0)));
    let cwd = project_dir();
    let output = run(&daemon, &["diff", LINKED], &cwd).await;
    assert_eq!((output.exit, output.stdout.as_str()), (3, ""));
    assert_eq!(
        bodies(&daemon, DIFF_TOOL).len(),
        2,
        "no request after the stall"
    );
}

/// A refusal in either shape the native tool returns exits 1 with its escaped message.
#[tokio::test]
async fn diff_reports_a_refusal_escaped_without_stdout() {
    let daemon = MockDaemon::start("operator").await;
    for reply in [
        json!({"success": false, "error": "diff\u{1b} refused"}),
        json!({"success": true, "result": {"error": "diff\u{1b} refused"}}),
    ] {
        daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
        daemon.enqueue("POST", DIFF_TOOL, 200, reply);
    }
    let cwd = project_dir();
    for _ in 0..2 {
        let output = run(&daemon, &["diff", LINKED], &cwd).await;
        assert_eq!(output.stderr, "diff\\u{1b} refused\n");
        assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    }
}

/// A 5xx body can quote backend output, so the diff read reports its status alone.
#[tokio::test]
async fn diff_reports_a_server_error_by_status_alone() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
    daemon.enqueue(
        "POST",
        DIFF_TOOL,
        500,
        json!({"detail": "backend said s3cret"}),
    );
    let cwd = project_dir();
    let output = run(&daemon, &["diff", LINKED], &cwd).await;
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
    assert!(!output.stderr.contains("s3cret"), "{}", output.stderr);
}

#[tokio::test]
async fn diff_refuses_a_malformed_page_without_stdout() {
    let good = page(text("ab"), 0, 2, 2, (1, 1));
    let mut cases = Vec::new();
    for (pointer, value) in [
        (
            "/result/content",
            json!({"encoding": "base64", "data": "%%%"}),
        ),
        (
            "/result/content",
            json!({"encoding": "rot13", "text": "ab"}),
        ),
        ("/result/content", json!("ab")),
        ("/result/complete", json!("yes")),
        ("/result/byte_end", json!("2")),
        ("/result/commits/total", json!(-1)),
        ("/result/manifest", json!(null)),
        ("/result/snapshot_hash", json!(7)),
    ] {
        let mut reply = good.clone();
        *reply.pointer_mut(pointer).expect("page field") = value;
        cases.push(reply);
    }
    cases.push(json!({"success": true, "result": []}));
    cases.push(json!([]));
    let daemon = MockDaemon::start("operator").await;
    for reply in &cases {
        daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
        daemon.enqueue("POST", DIFF_TOOL, 200, reply.clone());
    }
    let cwd = project_dir();
    for reply in &cases {
        let output = run(&daemon, &["diff", LINKED], &cwd).await;
        assert_eq!((output.exit, output.stdout.as_str()), (3, ""), "{reply}");
    }
}

/// A page whose range disagrees with the request or its own bytes exits 3 with no stdout.
#[tokio::test]
async fn diff_refuses_an_inconsistent_page_range_without_stdout() {
    let set = |mut reply: Value, pointer: &str, value: Value| {
        *reply.pointer_mut(pointer).expect("page field") = value;
        reply
    };
    let first = page(text("ab"), 0, 2, 6, (1, 1));
    let cases: Vec<Vec<Value>> = vec![
        // Starts away from the requested offset.
        vec![page(text("ab"), 1, 3, 3, (1, 1))],
        // Ends past its decoded bytes and claims completion.
        vec![page(text("ab"), 0, 5, 5, (1, 1))],
        // Claims completion short of the declared total.
        vec![set(first.clone(), "/result/complete", json!(true))],
        // Reaches the declared total but claims more remains.
        vec![set(
            page(text("ab"), 0, 2, 2, (1, 1)),
            "/result/complete",
            json!(false),
        )],
        vec![set(first.clone(), "/result/byte_start", json!("0"))],
        vec![set(first.clone(), "/result/total_bytes", json!(null))],
        // The second page skips bytes 2..4.
        vec![first.clone(), page(text("cd"), 4, 6, 6, (0, 0))],
    ];
    let daemon = MockDaemon::start("operator").await;
    for pages in &cases {
        daemon.enqueue("POST", TASK_TOOL, 200, resolved(LINKED));
        for reply in pages {
            daemon.enqueue("POST", DIFF_TOOL, 200, reply.clone());
        }
    }
    let cwd = project_dir();
    for pages in &cases {
        let output = run(&daemon, &["diff", LINKED], &cwd).await;
        assert_eq!((output.exit, output.stdout.as_str()), (3, ""), "{pages:?}");
    }
    assert_eq!(bodies(&daemon, DIFF_TOOL).len(), 8);
}

#[tokio::test]
async fn diff_help_matches_click() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    for arguments in [&["diff", "--help"][..], &["diff", "#4", "--help"]] {
        let output = run(&daemon, arguments, &cwd).await;
        assert_eq!(
            output.stdout,
            concat!(
                "Usage: gobby tasks diff [OPTIONS] TASK\n\n",
                "  Show diff for all commits linked to a task.\n\n",
                "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.\n\n",
                "Options:\n",
                "  -u, --uncommitted  Include uncommitted changes\n",
                "  --stats            Show stats only (no diff content)\n",
                "  --help             Show this message and exit.\n",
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
async fn diff_words_usage_errors_as_click_does() {
    let daemon = MockDaemon::start("operator").await;
    let cwd = project_dir();
    let usage = |error: &str| format!("{USAGE}Error: {error}\n");
    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec!["diff"], usage("Missing argument 'TASK'.")),
        (vec!["diff", "--stats"], usage("Missing argument 'TASK'.")),
        (
            vec!["diff", "a", "b"],
            usage("Got unexpected extra argument (b)"),
        ),
        (vec!["diff", "--bogus"], usage("No such option '--bogus'.")),
        (vec!["diff", "-x"], usage("No such option '-x'.")),
        (
            vec!["diff", "--stats=1"],
            "Error: Option '--stats' does not take a value.\n".into(),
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
    let escaped = run(&daemon, &["diff", "x1", "--b\u{1b}ad"], &cwd).await;
    assert_eq!(escaped.stderr, usage("No such option '--b\\u{1b}ad'."));
    assert!(daemon.requests().is_empty(), "usage errors send nothing");
}
