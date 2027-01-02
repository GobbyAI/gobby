//! `gobby sessions summarize`, ported dormant from `src/gobby/cli/sessions.py`.
//!
//! `-s` resolves through the daemon's session lookup; without it the newest active session
//! that is not a system session is read from the session list. The summary comes from the
//! native generate-summary route with the CLI's options body, and the client writes the
//! summary file itself as Python did. Every session and daemon here is synthetic.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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
const SYSTEM_SESSION: &str = "a3110000-0000-4000-8000-000000000002";
const LOOKUP_PATH: &str = "/api/mcp/gobby-sessions/tools/get_session";
const LIST_PATH: &str = "/api/sessions";
const GENERATE_PATH: &str = "/api/sessions/a3110000-0000-4000-8000-000000000001/generate-summary";
const TRANSCRIPT: &str = "/synthetic/home/transcript.jsonl";
const SYNTAX: &str = "Usage: gobby sessions summarize [OPTIONS] [NOTES_ARG]";
const HELP: &str = "Usage: gobby sessions summarize [OPTIONS] [NOTES_ARG]\n\n  Create a transcript-based archival summary for a session.\n\n  Extracts structured context from the session transcript: - Active gobby-task\n  - TodoWrite state - Files modified - Git commits and status - Initial goal -\n  Recent activity\n\n  Generates an LLM-powered summary with code-only fallback on failure.\n\n  Output destinations: - db: Save to database only - file: Write to file only\n  (in --path directory) - all: Save to both database and file\n\n  File output: summary saved as session_*.md.\n\n  If no session ID is provided, uses the current project's most recent active\n  session.\n\nOptions:\n  -s, --session-id TEXT   Session ID (defaults to current active session)\n  --output [db|file|all]  Where to save: db only, file only, or all (both)\n  --path TEXT             Directory path for file output\n  --notes TEXT            Additional notes to include in the summary\n  --help                  Show this message and exit.\n";
const LOGIN_HINT: &str =
    "Error: operator API key unavailable or unregistered; run: gobby auth login\n";
const FALLBACK_WARNING: &str =
    "LLM summary failed (Unable to generate a valid session summary), using code-only fallback";
const INVALID_ANSWER: &str = "Error: daemon returned an invalid summary response\n";

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

fn usage_error(problem: &str) -> String {
    format!("{SYNTAX}\nTry 'gobby sessions summarize --help' for help.\n\nError: {problem}\n")
}

fn row(transcript_path: Value) -> Value {
    json!({"found": true, "id": SESSION, "ref": "#1", "transcript_path": transcript_path})
}

fn lookup(daemon: &MockDaemon, result: Value) {
    daemon.enqueue(
        "POST",
        LOOKUP_PATH,
        200,
        json!({"success": true, "result": result}),
    );
}

fn facts() -> Value {
    json!({"active_task": false, "files_modified": 0, "git_commits": 1, "initial_goal": false})
}

fn reply(markdown: &str, persisted: bool, handoff: Value, warning: Value) -> Value {
    json!({
        "status": "success",
        "summary_markdown": markdown,
        "result": {"success": true},
        "response_time_ms": 1,
        "warning": warning,
        "handoff_context": handoff,
        "persisted": persisted,
    })
}

fn generated(daemon: &MockDaemon, body: Value) {
    daemon.enqueue("POST", GENERATE_PATH, 200, body);
}

async fn run_in(cwd: &TempDir, args: &[&str], daemon: &MockDaemon) -> OperatorOutput {
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args: Vec<String> = std::iter::once("summarize")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    sessions::run(&args, cwd.path(), &client).await
}

async fn summarize(args: &[&str], daemon: &MockDaemon) -> OperatorOutput {
    run_in(&project_dir(), args, daemon).await
}

fn recorded_args(case: &CliGolden) -> Vec<&str> {
    assert_eq!(case.invocation.argv[..2], ["sessions", "summarize"]);
    case.invocation.argv[2..]
        .iter()
        .map(String::as_str)
        .collect()
}

fn generate_body(daemon: &MockDaemon) -> Option<Value> {
    let requests = daemon.requests();
    let request = requests
        .iter()
        .find(|request| request.target == GENERATE_PATH)?;
    assert_eq!(request.method, "POST");
    request.body.clone()
}

fn list_query(daemon: &MockDaemon, target: &str) -> BTreeMap<String, String> {
    let url = reqwest::Url::parse(&format!("{}{target}", daemon.url())).expect("list URL");
    assert_eq!(url.path(), LIST_PATH);
    url.query_pairs().into_owned().collect()
}

fn created(output: &str, length: Option<usize>) -> String {
    let length = length.map_or(String::new(), |n| format!("  Summary length: {n} chars\n"));
    format!(
        "\nCreated handoff context for session a3110000-000\n  Output: {output}\n{length}  Active task: No\n  Files modified: 0\n  Git commits: 1\n  Initial goal: No\n"
    )
}

/// The one summary file in `dir`, its name checked against Python's
/// `session_<unix seconds>_<first 12 of the id>.md` with a time inside `window`.
fn summary_file(dir: &Path, window: (u64, u64)) -> (String, String) {
    let names: Vec<String> = std::fs::read_dir(dir)
        .expect("summary directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("utf-8")
        })
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    let name = names[0].clone();
    let stamp = name
        .strip_prefix("session_")
        .and_then(|rest| rest.strip_suffix("_a3110000-000.md"))
        .and_then(|stamp| stamp.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("unexpected summary file name {name}"));
    assert!(window.0 <= stamp && stamp <= window.1, "{stamp} {window:?}");
    let text = std::fs::read_to_string(dir.join(&name)).expect("summary file");
    (name, text)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
}

#[tokio::test]
async fn summarize_unknown_option_golden_replays_without_a_request() {
    let case = CliGolden::load("cli_v3_sessions_summarize_unknown_option").expect("golden");
    let daemon = MockDaemon::start("operator").await;
    let output = summarize(&recorded_args(&case), &daemon).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn summarize_unknown_session_golden_exits_one_silently_after_one_lookup() {
    let case = CliGolden::load("cli_v3_sessions_summarize_unknown_session").expect("golden");
    let daemon = MockDaemon::start("operator").await;
    lookup(
        &daemon,
        json!({"found": false, "error": "Session not found"}),
    );
    let output = summarize(&recorded_args(&case), &daemon).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].target, LOOKUP_PATH);
    assert_eq!(
        requests[0].body,
        Some(json!({"session_id": "a3110000-0000-4000-8000-000000000099"}))
    );
}

/// The recorded run's stdout replays. Its stderr holds Python's generation traceback, an
/// accepted difference: only the final warning line is printed here.
#[tokio::test]
async fn summarize_transcript_golden_replays_stdout_and_its_warning_line() {
    let case = CliGolden::load("cli_v3_sessions_summarize_transcript").expect("golden");
    assert_eq!(case.invocation.cwd.as_deref(), Some("project"));
    let warning_line = case
        .response
        .stderr
        .lines()
        .last()
        .expect("recorded warning line")
        .to_owned();
    assert_eq!(warning_line, format!("Warning: {FALLBACK_WARNING}"));
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    // 192 characters in 384 bytes: the length line counts characters, as Python did.
    let markdown = "é".repeat(192);
    generated(
        &daemon,
        reply(&markdown, true, facts(), json!(FALLBACK_WARNING)),
    );
    let output = summarize(&recorded_args(&case), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr),
        (
            case.response.exit,
            case.response.stdout.as_str(),
            format!("{warning_line}\n")
        )
    );
    assert_eq!(
        daemon.requests()[0].body,
        Some(json!({"session_id": SESSION}))
    );
    assert_eq!(
        generate_body(&daemon),
        Some(json!({"notes": "Synthetic archival note.", "fallback": "code", "persist": true}))
    );
}

#[tokio::test]
async fn summarize_parse_errors_match_click() {
    let daemon = MockDaemon::start("operator").await;
    let invalid_output = |value: &str| {
        usage_error(&format!(
            "Invalid value for '--output': '{value}' is not one of 'db', 'file', 'all'."
        ))
    };
    for (args, stderr) in [
        (
            &["--output"][..],
            "Error: Option '--output' requires an argument.\n".to_owned(),
        ),
        (
            &["--path"],
            "Error: Option '--path' requires an argument.\n".to_owned(),
        ),
        (
            &["--notes"],
            "Error: Option '--notes' requires an argument.\n".to_owned(),
        ),
        (
            &["-s"],
            "Error: Option '-s' requires an argument.\n".to_owned(),
        ),
        (
            &["--session-id"],
            "Error: Option '--session-id' requires an argument.\n".to_owned(),
        ),
        (
            &["--help=1"],
            "Error: Option '--help' does not take a value.\n".to_owned(),
        ),
        (&["--output", "x"], invalid_output("x")),
        (&["--output=nope"], invalid_output("nope")),
        (&["--output", "x", "a", "b"], invalid_output("x")),
        (
            &["a", "b"],
            usage_error("Got unexpected extra argument (b)"),
        ),
        (
            &["a", "b", "c"],
            usage_error("Got unexpected extra arguments (b c)"),
        ),
        (
            &["-sx", "--bogus"],
            usage_error("No such option '--bogus'."),
        ),
        (
            &["--bogus", "--output", "x"],
            usage_error("No such option '--bogus'."),
        ),
        (
            &["--bad\u{1b}[2J"],
            usage_error("No such option '--bad\\u{1b}[2J'."),
        ),
    ] {
        let output = summarize(args, &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (2, "", stderr),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn summarize_help_matches_python_and_the_group_lists_summarize() {
    let daemon = MockDaemon::start("operator").await;
    let output = summarize(&["-s", SESSION, "--help"], &daemon).await;
    assert_eq!((output.exit, output.stdout.as_str()), (0, HELP));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let group = sessions::run(&["--help".into()], cwd.path(), &client).await;
    assert!(
        group.stdout.ends_with(
            "\n  stats                Show session statistics.\n  summarize            Create a transcript-based archival summary for a...\n  terminate-terminal   Terminate a daemon-tracked terminal by terminal or...\n"
        ),
        "{}",
        group.stdout
    );
    assert!(daemon.requests().is_empty(), "help sent no request");
}

/// Python's `get_active_session_id`: the newest active session in the cwd project whose
/// source is not `system`, read here newest-first across list pages.
#[tokio::test]
async fn summarize_without_session_takes_the_newest_active_non_system_session() {
    for args in [&["--output", "db"][..], &["-s", "", "--output", "db"]] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue(
            "GET",
            LIST_PATH,
            200,
            json!({
                "sessions": [{"id": SYSTEM_SESSION, "source": "system", "transcript_path": TRANSCRIPT}],
                "count": 1,
                "next_cursor": {"updated_at": "2026-01-01T00:00:00+00:00", "id": SYSTEM_SESSION},
            }),
        );
        daemon.enqueue(
            "GET",
            LIST_PATH,
            200,
            json!({
                "sessions": [{"id": SESSION, "source": "claude", "transcript_path": TRANSCRIPT}],
                "count": 1,
                "next_cursor": null,
            }),
        );
        generated(&daemon, reply("# Summary", true, facts(), Value::Null));
        let output = summarize(args, &daemon).await;
        assert_eq!(
            (output.exit, output.stdout, output.stderr.as_str()),
            (
                0,
                format!(
                    "Saved summary to database: 9 chars\n{}",
                    created("db", Some(9))
                ),
                ""
            ),
            "{args:?}"
        );
        let requests = daemon.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        for request in &requests[..2] {
            let query = list_query(&daemon, &request.target);
            assert_eq!(query.get("status").map(String::as_str), Some("active"));
            assert_eq!(query.get("project_id").map(String::as_str), Some(PROJECT));
        }
        assert_eq!(
            list_query(&daemon, &requests[1].target)
                .get("cursor_id")
                .map(String::as_str),
            Some(SYSTEM_SESSION)
        );
        assert_eq!(requests[2].target, GENERATE_PATH);
    }
}

#[tokio::test]
async fn summarize_without_project_or_active_session_exits_one_silently() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({"sessions": [], "count": 0, "next_cursor": null}),
    );
    let cwd = tempfile::tempdir().expect("cwd without a project");
    let output = run_in(&cwd, &[], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "")
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let query = list_query(&daemon, &requests[0].target);
    assert_eq!(query.get("status").map(String::as_str), Some("active"));
    assert!(!query.contains_key("project_id"), "{query:?}");
}

#[tokio::test]
async fn summarize_without_transcript_path_prints_python_text_and_exits_zero() {
    for path in [Value::Null, json!("")] {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(path.clone()));
        let output = summarize(&["-s", "#1"], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (0, "", "Session a3110000-000 has no transcript path.\n"),
            "{path}"
        );
        assert_eq!(daemon.requests().len(), 1, "no generate request");
    }
}

#[tokio::test]
async fn summarize_file_output_writes_python_named_file_relative_to_cwd() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary\n", false, facts(), Value::Null));
    let cwd = project_dir();
    let before = now();
    let args = ["-s", SESSION, "--output", "file", "--path", "./out//notes/"];
    let output = run_in(&cwd, &args, &daemon).await;
    let after = now();
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    let (name, text) = summary_file(&cwd.path().join("out/notes"), (before, after));
    assert_eq!(text, "# Summary\n");
    assert_eq!(
        output.stdout,
        format!(
            "Saved summary to file: out/notes/{name}\n{}  File: out/notes/{name}\n",
            created("file", Some(10))
        )
    );
    assert_eq!(
        generate_body(&daemon),
        Some(json!({"notes": null, "fallback": "code", "persist": false}))
    );
}

#[tokio::test]
async fn summarize_all_saves_to_database_and_the_default_directory() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", true, facts(), Value::Null));
    let cwd = project_dir();
    let before = now();
    let output = run_in(&cwd, &["-s", SESSION], &daemon).await;
    let after = now();
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    let dir = cwd.path().join(".gobby/session_summaries");
    let (name, text) = summary_file(&dir, (before, after));
    assert_eq!(text, "# Summary");
    assert_eq!(
        output.stdout,
        format!(
            "Saved summary to database: 9 chars\nSaved summary to file: .gobby/session_summaries/{name}\n{}  File: .gobby/session_summaries/{name}\n",
            created("all", Some(9))
        )
    );
    assert_eq!(
        generate_body(&daemon),
        Some(json!({"notes": null, "fallback": "code", "persist": true}))
    );
}

const TILDE_TEST: &str =
    "sessions_summarize::summarize_tilde_path_with_repeated_separators_stays_under_home";
const TILDE_CHILD: &str = "GCLIENT_TEST_TILDE_OUTSIDE";

/// `Path.expanduser`: separators repeated after the tilde stay under `HOME`.
///
/// The parent reruns this test in a child process whose `HOME` is a temp dir. The
/// suffix names a second temp dir, so a rooted join and the correct home-relative
/// join both land in disposable storage.
#[test]
fn summarize_tilde_path_with_repeated_separators_stays_under_home() {
    if let Some(outside) = std::env::var_os(TILDE_CHILD) {
        let home = std::env::var_os("HOME").expect("child HOME");
        return tilde_child(Path::new(&home), Path::new(&outside));
    }
    let home = tempfile::tempdir().expect("temp home");
    let outside = tempfile::tempdir().expect("temp outside");
    let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([TILDE_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env("HOME", home.path())
        .env(TILDE_CHILD, outside.path())
        .output()
        .expect("child test");
    assert!(
        child.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        std::fs::read_dir(outside.path()).expect("outside").count(),
        0,
        "nothing written outside HOME"
    );
}

fn tilde_child(home: &Path, outside: &Path) {
    let suffix = outside
        .to_str()
        .expect("utf-8 temp path")
        .trim_start_matches('/');
    let raw = format!("~//{suffix}//notes//");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(json!(TRANSCRIPT)));
        generated(&daemon, reply("# Summary\n", false, facts(), Value::Null));
        let cwd = project_dir();
        let before = now();
        let args = ["-s", SESSION, "--output", "file", "--path", &raw];
        let output = run_in(&cwd, &args, &daemon).await;
        let after = now();
        assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
        let dir = home.join(suffix).join("notes");
        let (name, text) = summary_file(&dir, (before, after));
        assert_eq!(text, "# Summary\n");
        let shown = dir.join(&name).display().to_string();
        assert_eq!(
            output.stdout,
            format!(
                "Saved summary to file: {shown}\n{}  File: {shown}\n",
                created("file", Some(10))
            )
        );
    });
}

#[tokio::test]
async fn summarize_file_write_failure_is_reported_and_exits_zero() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", false, facts(), Value::Null));
    let cwd = project_dir();
    std::fs::write(cwd.path().join("blocker"), "a file").expect("blocking file");
    let args = ["-s", SESSION, "--output", "file", "--path", "blocker/sub"];
    let output = run_in(&cwd, &args, &daemon).await;
    assert_eq!((output.exit, output.stdout), (0, created("file", Some(9))));
    assert!(
        output.stderr.starts_with("Error writing file: ") && output.stderr.ends_with('\n'),
        "{}",
        output.stderr
    );
    assert_eq!(output.stderr.lines().count(), 1, "{}", output.stderr);
}

#[tokio::test]
async fn summarize_notes_option_beats_the_argument_and_previews_fifty_characters() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", true, facts(), Value::Null));
    let args = ["-s", SESSION, "--output", "db", "--notes", "", "positional"];
    let output = summarize(&args, &daemon).await;
    assert_eq!(
        output.stdout,
        format!(
            "Saved summary to database: 9 chars\n{}",
            created("db", Some(9))
        )
    );
    assert_eq!(
        generate_body(&daemon),
        Some(json!({"notes": "", "fallback": "code", "persist": true}))
    );

    let notes = "ü".repeat(60);
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", true, facts(), Value::Null));
    let output = summarize(&["-s", SESSION, "--output", "db", &notes], &daemon).await;
    assert_eq!(
        output.stdout,
        format!(
            "Saved summary to database: 9 chars\n{}  Notes: {}...\n",
            created("db", Some(9)),
            "ü".repeat(50)
        )
    );
    assert_eq!(
        generate_body(&daemon),
        Some(json!({"notes": notes, "fallback": "code", "persist": true}))
    );

    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", true, facts(), Value::Null));
    let args = ["-s", SESSION, "--output", "db", "--notes", "short"];
    let output = summarize(&args, &daemon).await;
    assert!(
        output
            .stdout
            .ends_with("  Initial goal: No\n  Notes: short\n"),
        "{}",
        output.stdout
    );
}

#[tokio::test]
async fn summarize_empty_summary_saves_nothing_and_prints_no_length() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("", false, facts(), Value::Null));
    let cwd = project_dir();
    let output = run_in(&cwd, &["-s", SESSION], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout, output.stderr.as_str()),
        (0, created("all", None), "")
    );
    assert!(!cwd.path().join(".gobby/session_summaries").exists());
}

/// The route reports `persisted: false` when the session row changed while the summary was
/// generated; Python's own write could not lose that race.
#[tokio::test]
async fn summarize_unpersisted_database_save_warns_instead_of_claiming_it() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", false, facts(), Value::Null));
    let output = summarize(&["-s", SESSION, "--output", "db"], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout, output.stderr.as_str()),
        (
            0,
            created("db", Some(9)),
            "Warning: summary not saved to database: the session changed while it was generated\n"
        )
    );
}

/// Without transcript facts from the daemon, the four fact lines are left out rather than
/// invented.
#[tokio::test]
async fn summarize_without_handoff_facts_omits_the_fact_lines() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(&daemon, reply("# Summary", true, Value::Null, Value::Null));
    let output = summarize(&["-s", SESSION, "--output", "db"], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str()),
        (
            0,
            "Saved summary to database: 9 chars\n\nCreated handoff context for session a3110000-000\n  Output: db\n  Summary length: 9 chars\n"
        )
    );
}

#[tokio::test]
async fn summarize_escapes_the_warning_notes_and_file_path() {
    let daemon = MockDaemon::start("operator").await;
    lookup(&daemon, row(json!(TRANSCRIPT)));
    generated(
        &daemon,
        reply("# Summary", false, facts(), json!("bad\u{1b}[2Jwarning")),
    );
    let cwd = project_dir();
    let args = [
        "-s",
        SESSION,
        "--output",
        "file",
        "--path",
        "bad\u{1b}dir",
        "--notes",
        "n\u{1b}[2J",
    ];
    let output = run_in(&cwd, &args, &daemon).await;
    assert_eq!(output.stderr, "Warning: bad\\u{1b}[2Jwarning\n");
    assert!(!output.stdout.contains('\u{1b}'), "{}", output.stdout);
    assert!(
        output.stdout.contains("\n  Notes: n\\u{1b}[2J\n"),
        "{}",
        output.stdout
    );
    assert!(
        output
            .stdout
            .starts_with("Saved summary to file: bad\\u{1b}dir/session_"),
        "{}",
        output.stdout
    );
    assert!(cwd.path().join("bad\u{1b}dir").is_dir());
}

#[tokio::test]
async fn summarize_maps_route_refusals_server_errors_and_invalid_answers() {
    for (status, body, stderr) in [
        (
            401,
            json!({"detail": "unauthorized"}),
            LOGIN_HINT.to_owned(),
        ),
        (
            404,
            json!({"detail": "Session not found"}),
            format!("Session not found: {SESSION}\n"),
        ),
        (
            422,
            json!({"detail": "Unable to generate a valid session summary"}),
            "Error: summarize refused (422): Unable to generate a valid session summary\n"
                .to_owned(),
        ),
        (
            403,
            json!({"detail": "bad\u{1b}[2Jdetail"}),
            "Error: summarize refused (403): bad\\u{1b}[2Jdetail\n".to_owned(),
        ),
        (
            503,
            json!({"detail": "LLM service not available"}),
            "Error: summarize refused (503): Service Unavailable\n".to_owned(),
        ),
        (
            500,
            json!({"detail": "internal secret"}),
            "Error: summarize refused (500): Internal Server Error\n".to_owned(),
        ),
        (
            200,
            json!({"status": "success", "summary_markdown": null, "persisted": true, "handoff_context": null, "warning": null}),
            INVALID_ANSWER.to_owned(),
        ),
        (
            200,
            json!({"status": "success", "summary_markdown": "# S", "handoff_context": null, "warning": null}),
            INVALID_ANSWER.to_owned(),
        ),
        (
            200,
            json!({"status": "success", "summary_markdown": "# S", "persisted": true, "handoff_context": {"active_task": "yes"}, "warning": null}),
            INVALID_ANSWER.to_owned(),
        ),
        (
            200,
            json!({"status": "success", "summary_markdown": "# S", "persisted": true, "handoff_context": null, "warning": 7}),
            INVALID_ANSWER.to_owned(),
        ),
    ] {
        let daemon = MockDaemon::start("operator").await;
        lookup(&daemon, row(json!(TRANSCRIPT)));
        daemon.enqueue("POST", GENERATE_PATH, status, body);
        let output = summarize(&["-s", SESSION, "--output", "db"], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (1, "", stderr),
            "{status}"
        );
        assert_eq!(daemon.requests().len(), 2, "{status}");
    }
}

#[tokio::test]
async fn summarize_lookup_and_list_failures_stop_before_the_generate_route() {
    for (status, stderr) in [
        (500, "Error: daemon could not look up the session\n"),
        (401, LOGIN_HINT),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue("POST", LOOKUP_PATH, status, json!({"detail": "boom"}));
        let output = summarize(&["-s", "#1"], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr),
            "{status}"
        );
        assert_eq!(daemon.requests().len(), 1, "{status}");
    }

    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", LIST_PATH, 200, json!({"count": 0}));
    let output = summarize(&[], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "Error: invalid session list response\n")
    );
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test]
async fn summarize_prints_only_the_status_of_a_list_server_error() {
    for status in [500, 504] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue("GET", LIST_PATH, status, json!({"detail": "server detail"}));
        let output = summarize(&[], &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (1, "", format!("Error: daemon returned HTTP {status}\n")),
            "{status}"
        );
        assert_eq!(daemon.requests().len(), 1, "{status}");
    }
}

/// Click parses every argument first: a parse error after `--help` wins, while `--help`
/// wins over the later choice and extra-argument checks.
#[tokio::test]
async fn summarize_help_follows_click_parse_order() {
    let daemon = MockDaemon::start("operator").await;
    for (args, exit, stdout, stderr) in [
        (
            &["--help", "--bogus"][..],
            2,
            "",
            usage_error("No such option '--bogus'."),
        ),
        (
            &["--help", "--output"],
            2,
            "",
            "Error: Option '--output' requires an argument.\n".to_owned(),
        ),
        (&["--output", "x", "--help"], 0, HELP, String::new()),
        (&["--help", "a", "b"], 0, HELP, String::new()),
    ] {
        let output = summarize(args, &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr),
            (exit, stdout, stderr),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}

/// A session id from the lookup or the list must be a UUID before it reaches a route or a
/// file name.
#[tokio::test]
async fn summarize_refuses_a_malformed_session_id_before_the_generate_route() {
    let daemon = MockDaemon::start("operator").await;
    lookup(
        &daemon,
        json!({"found": true, "id": "../evil", "ref": "#1", "transcript_path": TRANSCRIPT}),
    );
    let output = summarize(&["-s", "#1"], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "Error: daemon could not look up the session\n")
    );
    assert_eq!(daemon.requests().len(), 1);

    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        LIST_PATH,
        200,
        json!({
            "sessions": [{"id": "../evil", "source": "claude", "transcript_path": TRANSCRIPT}],
            "count": 1,
            "next_cursor": null,
        }),
    );
    let output = summarize(&[], &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "Error: invalid session list response\n")
    );
    assert_eq!(daemon.requests().len(), 1);
}
