//! `gobby sessions approve-dirty-paths`, ported dormant from
//! `src/gobby/cli/sessions_dirty_paths.py`. Every session, checkout and daemon here is
//! synthetic; nothing reaches a live daemon.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::{OperatorClient, OperatorOutput},
    sessions,
};
use serde_json::{json, Value};

const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const APPROVE_PATH: &str =
    "/api/sessions/a3110000-0000-4000-8000-000000000001/dirty-path-approvals";
const FINGERPRINT: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
const SYNTAX: &str = "Usage: gobby sessions approve-dirty-paths [OPTIONS] SESSION_REF PATHS...";
const LOGIN_HINT: &str =
    "Error: operator API key unavailable or unregistered; run: gobby auth login\n";

fn canonical(path: &Path) -> String {
    std::fs::canonicalize(path)
        .expect("canonical checkout")
        .to_str()
        .expect("utf-8 checkout")
        .to_owned()
}

fn approval(session_id: &str, approvals: Value) -> Value {
    json!({
        "session_id": session_id,
        "approvals": approvals,
        "cleared_overlaps": [],
        "released_calls": {},
    })
}

async fn approve(args: &[&str], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let args: Vec<String> = std::iter::once("approve-dirty-paths")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    sessions::run(&args, cwd, client).await
}

fn operator(daemon: &MockDaemon) -> OperatorClient {
    OperatorClient::new(daemon.url(), Some("operator")).expect("operator client")
}

fn usage_error(problem: &str) -> String {
    format!(
        "{SYNTAX}\nTry 'gobby sessions approve-dirty-paths --help' for help.\n\nError: {problem}\n"
    )
}

#[tokio::test]
async fn approve_dirty_paths_matches_recorded_cli() {
    let case = CliGolden::load("cli_v3_sessions_approve_dirty_paths").expect("recorded command");
    assert_eq!(case.invocation.cwd.as_deref(), Some("git"));
    assert_eq!(case.invocation.stdin.as_deref(), Some(""));
    let cwd = tempfile::tempdir().expect("synthetic checkout");
    let root = canonical(cwd.path());
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        APPROVE_PATH,
        200,
        approval(SESSION, json!({"README.md": FINGERPRINT})),
    );
    let argv: Vec<String> = case.invocation.argv[1..]
        .iter()
        .map(|arg| arg.replace("@root:cwd@", &root))
        .collect();
    let output = sessions::run(&argv, cwd.path(), &operator(&daemon)).await;
    let stdout = output
        .stdout
        .replace(&root, "@root:cwd@")
        .replace(SESSION, "@uuid:1@")
        .replace(FINGERPRINT, "@sha:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, APPROVE_PATH);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(
        requests[0].body,
        Some(json!({
            "checkout_root": root,
            "paths": ["README.md"],
            "reason": "Synthetic approval.",
        }))
    );
}

#[tokio::test]
async fn approve_resolves_a_relative_checkout_and_renders_every_section() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    std::fs::create_dir(cwd.path().join("repo")).expect("synthetic checkout");
    #[cfg(unix)]
    std::os::unix::fs::symlink("repo", cwd.path().join("link")).expect("checkout link");
    let checkout = if cfg!(unix) { "link" } else { "repo" };
    let root = canonical(&cwd.path().join("repo"));
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        "/api/sessions/fixture%237/dirty-path-approvals",
        200,
        json!({
            "session_id": SESSION,
            "approvals": {"b.txt": null, "a.txt": "sha-a", "c.txt": ""},
            "cleared_overlaps": ["b.txt", "a.txt"],
            "released_calls": {"owner-2": ["call-3"], "owner-1": ["call-1", "call-2"]},
        }),
    );
    let output = approve(
        &[
            "fixture#7",
            "b.txt",
            "--checkout",
            checkout,
            "--reason",
            "Synthetic.",
            "a.txt",
            "c.txt",
        ],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(output.stderr, "");
    assert_eq!(
        output.stdout,
        format!(
            "Approved for session {SESSION} in {root}:\n  a.txt (sha-a)\n  b.txt (absent)\n  c.txt (absent)\n  cleared overlap record: b.txt\n  cleared overlap record: a.txt\n  released in-flight calls of ended session owner-1: call-1, call-2\n  released in-flight calls of ended session owner-2: call-3\n"
        )
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].target,
        "/api/sessions/fixture%237/dirty-path-approvals"
    );
    assert_eq!(
        requests[0].body,
        Some(json!({
            "checkout_root": root,
            "paths": ["b.txt", "a.txt", "c.txt"],
            "reason": "Synthetic.",
        }))
    );
}

#[tokio::test]
async fn approve_usage_errors_match_click_and_send_nothing() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    let dir = cwd.path().to_str().expect("utf-8 cwd").to_owned();
    let file = cwd.path().join("plain.txt");
    std::fs::write(&file, "synthetic").expect("synthetic file");
    let file = file.to_str().expect("utf-8 file").to_owned();
    let missing = cwd.path().join("absent");
    let missing = missing.to_str().expect("utf-8 path").to_owned();
    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec![], usage_error("Missing argument 'SESSION_REF'.")),
        (vec!["s"], usage_error("Missing argument 'PATHS...'.")),
        (vec!["s", "p"], usage_error("Missing option '--checkout'.")),
        (
            vec!["s", "p", "--checkout", &dir],
            usage_error("Missing option '--reason'."),
        ),
        (
            vec!["s", "--reason", "r", "--checkout", &dir],
            usage_error("Missing argument 'PATHS...'."),
        ),
        (
            vec!["--checkout", &dir, "--reason", "r"],
            usage_error("Missing argument 'SESSION_REF'."),
        ),
        (
            vec!["s", "p", "--reason", "r", "--checkout", &missing],
            usage_error(&format!(
                "Invalid value for '--checkout': Directory '{missing}' does not exist."
            )),
        ),
        (
            vec!["s", "p", "--reason", "r", "--checkout", &file],
            usage_error(&format!(
                "Invalid value for '--checkout': Directory '{file}' is a file."
            )),
        ),
        (
            vec!["s", "p", "--checkout=", "--reason", "r"],
            usage_error("Invalid value for '--checkout': Directory '' does not exist."),
        ),
        (
            vec!["s", "p", "--checkout", "--reason", "r"],
            usage_error("Invalid value for '--checkout': Directory '--reason' does not exist."),
        ),
        (
            vec![
                "s",
                "p",
                "--checkout",
                &dir,
                "--reason",
                "r",
                "--checkout",
                &missing,
            ],
            usage_error(&format!(
                "Invalid value for '--checkout': Directory '{missing}' does not exist."
            )),
        ),
        (
            vec!["s", "p", "--checkout", &dir, "--synthetic-unknown"],
            usage_error("No such option '--synthetic-unknown'."),
        ),
        (
            vec!["--synthetic-unknown", "--help"],
            usage_error("No such option '--synthetic-unknown'."),
        ),
        (
            vec!["s", "p", "--reason=r", "--reason"],
            "Error: Option '--reason' requires an argument.\n".to_owned(),
        ),
    ];
    let daemon = MockDaemon::start("operator").await;
    let client = operator(&daemon);
    for (args, stderr) in cases {
        let output = approve(&args, cwd.path(), &client).await;
        assert_eq!(output.exit, 2, "{args:?}: {}", output.stderr);
        assert_eq!(output.stdout, "", "{args:?}");
        assert_eq!(output.stderr, stderr, "{args:?}");
    }
    assert!(daemon.requests().is_empty(), "usage errors sent no request");
}

#[cfg(unix)]
#[tokio::test]
async fn approve_refuses_an_unreadable_checkout() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    let locked = cwd.path().join("locked");
    std::fs::create_dir(&locked).expect("synthetic checkout");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("lock checkout");
    let daemon = MockDaemon::start("operator").await;
    let output = approve(
        &["s", "p", "--checkout", "locked", "--reason", "r"],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
        .expect("unlock checkout");
    assert_eq!(output.exit, 2, "{}", output.stderr);
    assert_eq!(
        output.stderr,
        usage_error("Invalid value for '--checkout': Directory 'locked' is not readable.")
    );
    assert!(daemon.requests().is_empty(), "usage error sent no request");
}

#[tokio::test]
async fn approve_help_matches_click_and_the_group_lists_it() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    let daemon = MockDaemon::start("operator").await;
    let client = operator(&daemon);
    let output = approve(&["s", "--help"], cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{SYNTAX}\n\n  Let SESSION_REF write exactly PATHS, dirty with no live owner, in one\n  checkout.\n\n  Agent sessions are refused unless their installed definition exempts them from\n  the configured refusal rules. The daemon accepts the approval only from the\n  bootstrap operator API key, so run `gobby auth login` first. SESSION_REF is a\n  session UUID or <project>#N. Each path stays approved only while its content\n  matches what it is now. A new approval replaces the session's earlier one for\n  the checkout. The approval also clears the session's overlap records for PATHS\n  and retires in-flight calls that ended sessions left in the checkout; the\n  reason is recorded with it.\n\nOptions:\n  --checkout DIRECTORY  Checkout root the paths belong to.  [required]\n  --reason TEXT         Why these paths are released. Recorded with the\n                        approval.  [required]\n  --help                Show this message and exit.\n")
    );
    let group = sessions::run(&["--help".into()], cwd.path(), &client).await;
    assert_eq!(group.exit, 0, "{}", group.stderr);
    assert_eq!(
        group.stdout,
        "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...\n\n  Manage sessions.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  approve-dirty-paths  Let SESSION_REF write exactly PATHS, dirty with no...\n  delete               Delete a session.\n  list                 List sessions with optional filtering.\n  messages             Show messages for a session.\n  restore              Restore session transcript(s) from gzip archives...\n  show                 Show details for a session.\n  stats                Show session statistics.\n  summarize            Create a transcript-based archival summary for a...\n  terminate-terminal   Terminate a daemon-tracked terminal by terminal or...\n"
    );
    assert!(daemon.requests().is_empty(), "help sent no request");
}

async fn answered(status: u16, body: Value) -> OperatorOutput {
    let cwd = tempfile::tempdir().expect("synthetic checkout");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", APPROVE_PATH, status, body);
    let output = approve(
        &[SESSION, "README.md", "--checkout", ".", "--reason", "r"],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    assert_eq!(daemon.requests().len(), 1, "one approval request");
    output
}

#[tokio::test]
async fn approve_reports_daemon_refusals_like_python() {
    let cases = [
        (
            403,
            json!({"detail": "Operator API key required"}),
            "Error: approval refused (403): Operator API key required\n",
        ),
        (
            404,
            json!({"detail": "Session not found: fixture"}),
            "Error: approval refused (404): Session not found: fixture\n",
        ),
        (
            422,
            json!({"detail": [{"msg": "field required"}]}),
            "Error: approval refused (422): [{\"msg\":\"field required\"}]\n",
        ),
        (
            400,
            json!({"error": "synthetic"}),
            "Error: approval refused (400): {\"error\":\"synthetic\"}\n",
        ),
        (
            400,
            json!({"detail": "bad\u{1b}[31m reason"}),
            "Error: approval refused (400): bad\\u{1b}[31m reason\n",
        ),
        (
            500,
            json!({"detail": "synthetic-internal-detail"}),
            "Error: approval refused (500): Internal Server Error\n",
        ),
    ];
    for (status, body, stderr) in cases {
        let output = answered(status, body).await;
        assert_eq!(output.exit, 1, "{status}: {}", output.stderr);
        assert_eq!(output.stdout, "", "{status}");
        assert_eq!(output.stderr, stderr, "{status}");
    }
}

#[tokio::test]
async fn approve_prints_the_login_hint_for_a_rejected_key() {
    let cwd = tempfile::tempdir().expect("synthetic checkout");
    let daemon = MockDaemon::start("operator").await;
    let args = [SESSION, "README.md", "--checkout", ".", "--reason", "r"];
    let stale = OperatorClient::new(daemon.url(), Some("stale")).expect("stale client");
    let output = approve(&args, cwd.path(), &stale).await;
    assert_eq!(output.exit, 1, "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, LOGIN_HINT);
    let output = answered(401, json!({"detail": "synthetic"})).await;
    assert_eq!(output.exit, 1, "{}", output.stderr);
    assert_eq!(output.stderr, LOGIN_HINT);
}

#[tokio::test]
async fn approve_without_operator_key_sends_nothing() {
    let cwd = tempfile::tempdir().expect("synthetic checkout");
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), None).expect("keyless client");
    let args = [SESSION, "README.md", "--checkout", ".", "--reason", "r"];
    let output = approve(&args, cwd.path(), &client).await;
    assert_eq!(daemon.http_request_count(), 0, "approval sent a request");
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", LOGIN_HINT)
    );
}

#[tokio::test]
async fn approve_reports_an_unreachable_daemon_without_detail() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
    let url = format!("http://{}", listener.local_addr().expect("port"));
    drop(listener);
    let cwd = tempfile::tempdir().expect("synthetic checkout");
    let client = OperatorClient::new(&url, Some("operator")).expect("operator client");
    let output = approve(
        &[SESSION, "README.md", "--checkout", ".", "--reason", "r"],
        cwd.path(),
        &client,
    )
    .await;
    assert_eq!(output.exit, 1, "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, "Error: daemon request failed\n");
}

#[tokio::test]
async fn approve_rejects_a_malformed_answer() {
    for body in [
        json!({"approvals": {}, "cleared_overlaps": [], "released_calls": {}}),
        json!({"session_id": SESSION, "approvals": {"a": 7}, "cleared_overlaps": [], "released_calls": {}}),
        json!({"session_id": SESSION, "approvals": {}, "cleared_overlaps": [1], "released_calls": {}}),
        json!({"session_id": SESSION, "approvals": {}, "cleared_overlaps": [], "released_calls": {"o": "c"}}),
    ] {
        let output = answered(200, body).await;
        assert_eq!(output.exit, 1, "{}", output.stderr);
        assert_eq!(output.stdout, "");
        assert_eq!(
            output.stderr,
            "Error: daemon returned an invalid approval response\n"
        );
    }
}

#[tokio::test]
async fn approve_escapes_daemon_and_caller_text() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    std::fs::create_dir(cwd.path().join("co\u{7}")).expect("synthetic checkout");
    let root = canonical(&cwd.path().join("co\u{7}"));
    let shown_root = root.replace('\u{7}', "\\u{7}");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        APPROVE_PATH,
        200,
        json!({
            "session_id": "s\u{1b}[2J",
            "approvals": {"p\u{9b}": "f\u{202e}"},
            "cleared_overlaps": ["o\r"],
            "released_calls": {"w\u{0}": ["c\n1"]},
        }),
    );
    let output = approve(
        &[SESSION, "p", "--checkout", "co\u{7}", "--reason", "r"],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Approved for session s\\u{{1b}}[2J in {shown_root}:\n  p\\u{{9b}} (f\\u{{202e}})\n  cleared overlap record: o\\r\n  released in-flight calls of ended session w\\u{{0}}: c\\n1\n"
        )
    );
    let output = approve(
        &[SESSION, "p", "--checkout", "gone\u{1b}", "--reason", "r"],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    assert_eq!(output.exit, 2, "{}", output.stderr);
    assert_eq!(
        output.stderr,
        usage_error("Invalid value for '--checkout': Directory 'gone\\u{1b}' does not exist.")
    );
    assert_eq!(daemon.requests().len(), 1, "only the valid call was sent");
}

#[tokio::test]
async fn approve_resolves_the_checkout_against_the_given_cwd() {
    let cwd = tempfile::tempdir().expect("synthetic cwd");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", APPROVE_PATH, 200, approval(SESSION, json!({})));
    let output = approve(
        &[SESSION, "p", "--checkout", ".", "--reason", "r"],
        cwd.path(),
        &operator(&daemon),
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Approved for session {SESSION} in {}:\n",
            canonical(cwd.path())
        )
    );
}
