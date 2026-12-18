//! `gobby sessions restore`, ported dormant from `src/gobby/cli/sessions.py`.
//!
//! The reference resolves through the daemon's session lookup and the restore runs on the
//! native restore-transcript route. `--path` and `--all` are owed features, refused before any
//! request, so the three recorded goldens (all of which pass `--path`) stay open rows. Every
//! session and daemon here is synthetic; nothing reaches a live daemon.

use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::{OperatorClient, OperatorOutput},
    sessions,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const LOOKUP_PATH: &str = "/api/mcp/gobby-sessions/tools/get_session";
const RESTORE_PATH: &str = "/api/sessions/a3110000-0000-4000-8000-000000000001/restore-transcript";
const TRANSCRIPT: &str = "/synthetic/home/transcript.jsonl";
const SYNTAX: &str = "Usage: gobby sessions restore [OPTIONS] [SESSION_REF]";
const HELP: &str = "Usage: gobby sessions restore [OPTIONS] [SESSION_REF]\n\n  Restore session transcript(s) from gzip archives to disk.\n\n  Useful when the CLI has purged the original transcript file but you want to\n  resume the session.\n\nOptions:\n  --all            Restore all sessions with archives\n  -p, --path TEXT  Override target path for restore\n  --json           Output as JSON\n  --help           Show this message and exit.\n";
const LOGIN_HINT: &str =
    "Error: operator API key unavailable or unregistered; run: gobby auth login\n";

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

fn usage_error(problem: &str) -> String {
    format!("{SYNTAX}\nTry 'gobby sessions restore --help' for help.\n\nError: {problem}\n")
}

fn row(external_id: Value, transcript_path: Value) -> Value {
    json!({
        "found": true,
        "id": SESSION,
        "ref": "#1",
        "external_id": external_id,
        "transcript_path": transcript_path,
    })
}

fn lookup(daemon: &MockDaemon, result: Value) {
    daemon.enqueue(
        "POST",
        LOOKUP_PATH,
        200,
        json!({"success": true, "result": result}),
    );
}

fn restored(daemon: &MockDaemon, path: &str) {
    daemon.enqueue(
        "POST",
        RESTORE_PATH,
        200,
        json!({"status": "restored", "session_id": SESSION, "path": path, "size": 12}),
    );
}

async fn restore(args: &[&str], daemon: &MockDaemon) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args: Vec<String> = std::iter::once("restore")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    sessions::run(&args, cwd.path(), &client).await
}

fn assert_lookup(daemon: &MockDaemon, reference: &str, total: usize) {
    let requests = daemon.requests();
    assert_eq!(requests.len(), total, "{requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, LOOKUP_PATH);
    assert_eq!(requests[0].body, Some(json!({"session_id": reference})));
}

#[tokio::test]
async fn restore_goldens_refuse_the_owed_path_option_before_any_request() {
    for name in [
        "cli_v3_sessions_restore_archived",
        "cli_v3_sessions_restore_missing_archive",
        "cli_v3_sessions_restore_unknown_session",
    ] {
        let case = CliGolden::load(name).expect("recorded restore command");
        assert_eq!(case.invocation.argv[..2], ["sessions", "restore"]);
        assert!(case.invocation.argv.iter().any(|arg| arg == "--path"));
        let daemon = MockDaemon::start("operator").await;
        let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
        let cwd = project_dir();
        let output = sessions::run(&case.invocation.argv[1..], cwd.path(), &client).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (
                2,
                "",
                usage_error("Option '--path' is not yet supported.").as_str()
            ),
            "{name}"
        );
        assert!(daemon.requests().is_empty(), "{name} sent a request");
    }
}

#[tokio::test]
async fn restore_refuses_all_before_any_request_and_names_it_first() {
    let daemon = MockDaemon::start("operator").await;
    for args in [
        &["--all"][..],
        &["--all", "--json"],
        &[SESSION, "--path", TRANSCRIPT, "--all"],
    ] {
        let output = restore(args, &daemon).await;
        assert_eq!(output.exit, 2, "{args:?}");
        assert_eq!(
            output.stderr,
            usage_error("Option '--all' is not yet supported."),
            "{args:?}"
        );
        assert_eq!(output.stdout, "");
    }
    for args in [
        &["-pX", SESSION][..],
        &[SESSION, "--path=X"],
        &["-p", "X", SESSION],
    ] {
        let output = restore(args, &daemon).await;
        assert_eq!(
            (output.exit, output.stderr),
            (2, usage_error("Option '--path' is not yet supported.")),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty(), "refusals sent no request");
}

#[tokio::test]
async fn restore_without_reference_asks_for_one_before_refusing_path() {
    let daemon = MockDaemon::start("operator").await;
    for args in [&[][..], &["--json"], &["--path", TRANSCRIPT]] {
        let output = restore(args, &daemon).await;
        assert_eq!(output.exit, 2, "{args:?}");
        assert_eq!(
            output.stderr,
            usage_error("Provide a session reference or use --all"),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn restore_parse_errors_match_click() {
    let daemon = MockDaemon::start("operator").await;
    for (args, stderr) in [
        (
            &["-p"][..],
            "Error: Option '-p' requires an argument.\n".to_owned(),
        ),
        (
            &[SESSION, "--path"],
            "Error: Option '--path' requires an argument.\n".to_owned(),
        ),
        (
            &["--bogus", SESSION],
            usage_error("No such option '--bogus'."),
        ),
        (
            &[SESSION, "extra"],
            usage_error("Got unexpected extra argument (extra)"),
        ),
        (
            &[SESSION, "a", "b"],
            usage_error("Got unexpected extra arguments (a b)"),
        ),
        // Click reports a flag given a value with the error line alone, without usage.
        (
            &["--json=1", SESSION],
            "Error: Option '--json' does not take a value.\n".to_owned(),
        ),
        (
            &["--all=1"],
            "Error: Option '--all' does not take a value.\n".to_owned(),
        ),
        (
            &["--help=1"],
            "Error: Option '--help' does not take a value.\n".to_owned(),
        ),
    ] {
        let output = restore(args, &daemon).await;
        assert_eq!((output.exit, output.stderr), (2, stderr), "{args:?}");
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn restore_help_matches_python_and_the_group_lists_restore() {
    let daemon = MockDaemon::start("operator").await;
    let output = restore(&[SESSION, "--help"], &daemon).await;
    assert_eq!((output.exit, output.stdout.as_str()), (0, HELP));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let group = sessions::run(&["--help".into()], cwd.path(), &client).await;
    assert!(
        group.stdout.contains(
            "\n  list                 List sessions with optional filtering.\n  restore              Restore session transcript(s) from gzip archives...\n  show                 "
        ),
        "{}",
        group.stdout
    );
    assert!(daemon.requests().is_empty(), "help sent no request");
}

#[tokio::test]
async fn restore_unknown_reference_prints_python_text_after_one_lookup() {
    let daemon = MockDaemon::start("operator").await;
    lookup(
        &daemon,
        json!({"found": false, "error": "Session #7 not found"}),
    );
    let output = restore(&["#7"], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "Error: Session '#7' not found\n")
    );
    assert_lookup(&daemon, "#7", 1);

    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, json!({"found": false}));
    let output = restore(&["bad\u{1b}[2Jref"], &daemon).await;
    assert_eq!(
        output.stderr,
        "Error: Session 'bad\\u{1b}[2Jref' not found\n"
    );
}

#[tokio::test]
async fn restore_checks_external_id_then_transcript_path_on_the_looked_up_row() {
    for (external_id, path, stderr) in [
        (
            json!(""),
            json!(TRANSCRIPT),
            "Session not found or missing external_id.\n",
        ),
        (
            json!(null),
            json!(TRANSCRIPT),
            "Session not found or missing external_id.\n",
        ),
        (
            json!(""),
            json!(null),
            "Session not found or missing external_id.\n",
        ),
        (
            json!("ext-1"),
            json!(null),
            "No transcript_path for session.\n",
        ),
        (
            json!("ext-1"),
            json!(""),
            "No transcript_path for session.\n",
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(external_id.clone(), path.clone()));
        let output = restore(&[SESSION], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{external_id} {path}"
        );
        assert_lookup(&daemon, SESSION, 1);
    }
}

#[tokio::test]
async fn restore_text_posts_the_looked_up_uuid_and_prints_python_lines() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
    restored(&daemon, TRANSCRIPT);
    let output = restore(&["#1"], &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("Restored a3110000-000 -> {TRANSCRIPT}\n\nRestored 1 transcript(s)\n")
    );
    assert_eq!(output.stderr, "");
    assert_lookup(&daemon, "#1", 2);
    let requests = daemon.requests();
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, RESTORE_PATH);
    assert_eq!(requests[1].body, None);
}

#[tokio::test]
async fn restore_reports_the_path_the_route_restored_to() {
    // A hook writer can move transcript_path between the lookup and the restore; the route
    // restores to the row it rereads, so its reply names the real destination.
    let moved = "/synthetic/home/moved.jsonl";
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
    restored(&daemon, moved);
    let output = restore(&[SESSION], &daemon).await;
    assert_eq!(
        output.stdout,
        format!("Restored a3110000-000 -> {moved}\n\nRestored 1 transcript(s)\n")
    );

    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
    restored(&daemon, moved);
    let output = restore(&[SESSION, "--json"], &daemon).await;
    let rows: Value = serde_json::from_str(&output.stdout).expect("json output");
    assert_eq!(rows[0]["path"], moved);
}

#[tokio::test]
async fn restore_json_prints_python_list_of_one() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
    restored(&daemon, TRANSCRIPT);
    let output = restore(&["--json", SESSION], &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "[\n  {{\n    \"session_id\": \"{SESSION}\",\n    \"path\": \"{TRANSCRIPT}\",\n    \"status\": \"restored\"\n  }}\n]\n"
        )
    );
    assert_lookup(&daemon, SESSION, 2);
}

#[tokio::test]
async fn restore_maps_native_not_found_details_to_python_texts() {
    for (detail, stderr) in [
        (
            "No transcript archive found or original still exists",
            "No archive found or original file still exists.\n",
        ),
        (
            "Session not found",
            "Session not found or missing external_id.\n",
        ),
        (
            "Session missing external_id/transcript_path",
            "No transcript_path for session.\n",
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
        daemon.enqueue("POST", RESTORE_PATH, 404, json!({"detail": detail}));
        let output = restore(&[SESSION], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{detail}"
        );
        assert_eq!(daemon.requests().len(), 2);
    }
}

#[tokio::test]
async fn restore_reports_refusals_server_errors_and_invalid_answers() {
    for (status, body, stderr) in [
        (
            403,
            json!({"detail": "Session belongs to another machine"}),
            "Error: restore refused (403): Session belongs to another machine\n",
        ),
        (
            404,
            json!({"detail": "bad\u{1b}[2Jdetail"}),
            "Error: restore refused (404): bad\\u{1b}[2Jdetail\n",
        ),
        (
            500,
            json!({"detail": "internal secret"}),
            "Error: restore refused (500): Internal Server Error\n",
        ),
        (
            200,
            json!({"status": "skipped"}),
            "Error: daemon returned an invalid restore response\n",
        ),
        (
            200,
            json!({"status": "restored", "session_id": SESSION, "path": ""}),
            "Error: daemon returned an invalid restore response\n",
        ),
        (
            200,
            json!({"status": "restored", "session_id": SESSION}),
            "Error: daemon returned an invalid restore response\n",
        ),
        (401, json!({"detail": "unauthorized"}), LOGIN_HINT),
    ] {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(json!("ext-1"), json!(TRANSCRIPT)));
        daemon.enqueue("POST", RESTORE_PATH, status, body);
        let output = restore(&[SESSION], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{status}"
        );
    }
}

#[tokio::test]
async fn restore_lookup_failures_stop_before_the_restore_route() {
    for (status, body, stderr) in [
        (401, json!({"detail": "unauthorized"}), LOGIN_HINT),
        (
            200,
            json!({"success": false, "error": "tool failed"}),
            "Error: daemon could not look up the session\n",
        ),
        (
            200,
            json!({"success": true, "result": {"error": "no found flag"}}),
            "Error: daemon could not look up the session\n",
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue("POST", LOOKUP_PATH, status, body);
        let output = restore(&[SESSION], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{status}"
        );
        assert_eq!(daemon.requests().len(), 1, "{status}");
    }
}

#[tokio::test]
async fn restore_escapes_the_restored_path_in_text_and_keeps_it_in_json() {
    let path = "/synthetic/home/bad\u{1b}[2J.jsonl";
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(path)));
    restored(&daemon, path);
    let output = restore(&[SESSION], &daemon).await;
    assert_eq!(
        output.stdout,
        "Restored a3110000-000 -> /synthetic/home/bad\\u{1b}[2J.jsonl\n\nRestored 1 transcript(s)\n"
    );

    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!("ext-1"), json!(path)));
    restored(&daemon, path);
    let output = restore(&[SESSION, "--json"], &daemon).await;
    let rows: Value = serde_json::from_str(&output.stdout).expect("json output");
    assert_eq!(rows[0]["path"], path);
    assert!(!output.stdout.contains('\u{1b}'), "{}", output.stdout);
}
