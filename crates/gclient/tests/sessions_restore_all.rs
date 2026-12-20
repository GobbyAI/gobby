//! `gobby sessions restore --all` (#26880, RED 4783), ported dormant from
//! `src/gobby/cli/sessions.py`.
//!
//! `--all` wins over a reference and ignores `--path`, as Python's command does. One POST to
//! the native restore-transcripts route restores every archive; gclient prints Python's lines,
//! or the list with `--json`, and exits 0. Only an answer carrying the batch header is the
//! route's own. Every session and daemon here is synthetic.

use super::*;

const BATCH_PATH: &str = "/api/sessions/restore-transcripts";
const OTHER: &str = "b2220000-0000-4000-8000-000000000002";

fn batch(list: Value) -> Reply {
    Reply::Batch(200, list, true)
}

fn items() -> Value {
    json!([
        {"session_id": SESSION, "path": "/synthetic/home/a.jsonl", "status": "restored"},
        {"external_id": "ext-none", "status": "skipped", "reason": "no session/path"},
        {"session_id": OTHER, "status": "skipped", "reason": "original exists"},
        {"session_id": SESSION, "status": "skipped", "reason": "outside transcript folders"},
    ])
}

fn one_post(daemon: &RawDaemon) {
    assert_eq!(
        daemon.seen(),
        vec![Seen {
            method: "POST".into(),
            target: BATCH_PATH.into(),
            body: None,
        }]
    );
}

/// C1: Python's text: each restored row, then the skipped block, then the total.
#[tokio::test]
async fn restore_all_prints_python_lines_after_one_post() {
    let daemon = RawDaemon::start(vec![batch(items())]).await;
    let cwd = project_dir();
    let output = run(&["--all"], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (
            0,
            "Restored a3110000-000 -> /synthetic/home/a.jsonl\n\
             \nSkipped 3 session(s)\n\
             \x20 ext-none: no session/path\n\
             \x20 b2220000-000: original exists\n\
             \x20 a3110000-000: outside transcript folders\n\
             \nRestored 1 transcript(s)\n",
            ""
        )
    );
    one_post(&daemon);
}

/// C2: `--json` prints the route's list as Python's `json.dumps(indent=2)` does.
#[tokio::test]
async fn restore_all_json_prints_the_list_with_python_indent() {
    let daemon = RawDaemon::start(vec![batch(items())]).await;
    let cwd = project_dir();
    let output = run(&["--all", "--json"], cwd.path(), &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let expected = format!(
        "[\n  {{\n    \"session_id\": \"{SESSION}\",\n    \"path\": \"/synthetic/home/a.jsonl\",\n    \"status\": \"restored\"\n  }},\n  {{\n    \"external_id\": \"ext-none\",\n    \"status\": \"skipped\",\n    \"reason\": \"no session/path\"\n  }},\n  {{\n    \"session_id\": \"{OTHER}\",\n    \"status\": \"skipped\",\n    \"reason\": \"original exists\"\n  }},\n  {{\n    \"session_id\": \"{SESSION}\",\n    \"status\": \"skipped\",\n    \"reason\": \"outside transcript folders\"\n  }}\n]\n"
    );
    assert_eq!(output.stdout, expected);
    one_post(&daemon);
}

/// C3: `--all` ignores a reference and `--path`: no lookup, no download, one POST.
#[tokio::test]
async fn restore_all_wins_over_a_reference_and_a_path() {
    for args in [
        &["--all", SESSION][..],
        &[SESSION, "--path", "/synthetic/elsewhere.jsonl", "--all"],
        &["--path", "", "--all", "--json"],
    ] {
        let daemon = RawDaemon::start(vec![batch(json!([]))]).await;
        let cwd = project_dir();
        let output = run(args, cwd.path(), &daemon).await;
        assert_eq!(output.exit, 0, "{args:?}: {}", output.stderr);
        one_post(&daemon);
    }
}

/// C4: nothing restored or skipped still prints Python's total.
#[tokio::test]
async fn restore_all_with_no_archives_prints_a_zero_total() {
    let daemon = RawDaemon::start(vec![batch(json!([]))]).await;
    let cwd = project_dir();
    let output = run(&["--all"], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (0, "\nRestored 0 transcript(s)\n", "")
    );

    let daemon = RawDaemon::start(vec![batch(json!([]))]).await;
    let output = run(&["--all", "--json"], cwd.path(), &daemon).await;
    assert_eq!((output.exit, output.stdout.as_str()), (0, "[]\n"));
}

/// C5: an answer that is not the route's own marked list is refused, and a refusal keeps the
/// verb's refusal text.
#[tokio::test]
async fn restore_all_refuses_anything_but_a_marked_list() {
    for reply in [
        Reply::Batch(200, items(), false),
        batch(json!({"status": "restored"})),
        batch(json!([{"status": "skipped"}])),
        batch(json!([{"session_id": SESSION, "status": "restored"}])),
        batch(json!([{"external_id": "x", "status": "skipped", "reason": "other"}])),
    ] {
        let daemon = RawDaemon::start(vec![reply]).await;
        let cwd = project_dir();
        let output = run(&["--all"], cwd.path(), &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", INVALID)
        );
        one_post(&daemon);
    }
    for (status, body, stderr) in [
        (
            403,
            json!({"detail": "Session belongs to another machine"}),
            "Error: restore refused (403): Session belongs to another machine\n",
        ),
        (401, json!({"detail": "missing_auth"}), LOGIN_HINT),
        (
            500,
            json!({"detail": "Internal server error"}),
            "Error: restore refused (500): Internal Server Error\n",
        ),
    ] {
        let daemon = RawDaemon::start(vec![Reply::Batch(status, body, false)]).await;
        let cwd = project_dir();
        let output = run(&["--all"], cwd.path(), &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{status}"
        );
        one_post(&daemon);
    }
}
