use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::OperatorOutput,
    operator_dispatch::{self, OperatorContext},
};
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::Path;

const LIST: &str = "/api/source-control/worktrees/operator";
const CLAIM_SESSION: &str = "/api/source-control/worktrees/operator/claim-session";
const STALE: &str = "/api/mcp/gobby-worktrees/tools/detect_stale_worktrees";
const STATS: &str = "/api/mcp/gobby-worktrees/tools/get_worktree_stats";
const CLEANUP: &str = "/api/mcp/gobby-worktrees/tools/cleanup_stale_worktrees";
const WORKTREE: &str = "a3110000-0000-4000-8000-000000000003";
const UNKNOWN: &str = "a3110000-0000-4000-8000-000000000099";
const REMOTE: &str = "a3110000-0000-4000-8000-000000000098";
const REMOTE_MACHINE: &str = "eceac6f2-5a13-4b0e-992c-ff7a2d39fcc8";
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const MACHINE: &str = "eceac6f2-5a13-4b0e-992c-ff7a2d39fcc7";
const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const TIME: &str = "2026-01-01T00:00:00+00:00";

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v3_worktrees_{name}")).expect("worktree corpus case")
}

fn context(home: &Path, url: &str) -> OperatorContext {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: fixture-token\n")
        .expect("fake bootstrap token");
    OperatorContext {
        config_path: None,
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(url.to_owned()),
    }
}

fn claim_daemon(home: &Path) -> gobby_core::pid_file::PidFileClaim {
    use gobby_core::pid_file::{claim_pid_file, Role};

    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon")
        .expect("fixture daemon claim is free")
}

fn row(home: &Path) -> Value {
    let fixture = golden("show_seeded")
        .response
        .stdout
        .replace("@uuid:1@", WORKTREE)
        .replace("@uuid:2@", PROJECT)
        .replace("@uuid:3@", MACHINE)
        .replace("@uuid:4@", SESSION)
        .replace("@ts:1@", TIME);
    let mut row: Value = serde_json::from_str(&fixture).expect("recorded worktree row");
    row["worktree_path"] = json!(home.join("synthetic-worktree"));
    row["transport_only"] = json!(true);
    row.as_object_mut().expect("worktree object").sort_keys();
    row
}

async fn run(context: &OperatorContext, args: &[&str]) -> OperatorOutput {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    operator_dispatch::run(&args, context).await
}

async fn assert_unverified_listener_refusal(context: &OperatorContext) {
    for args in [
        &["worktrees", "list"][..],
        &["worktrees", "show", WORKTREE],
        &["worktrees", "stale"],
        &["worktrees", "stats"],
    ] {
        let output = run(context, args).await;
        assert_eq!(output.exit, 1, "{} should refuse", args[1]);
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            "Error: Cannot verify the local Gobby daemon listener\n"
        );
    }
}

async fn assert_default_client_refuses(context: &OperatorContext) {
    let client = context.client().expect("valid local daemon URL");
    let error = client
        .request(reqwest::Method::GET, &["test-listener"], &[], None, None)
        .await
        .err()
        .expect("refuse unverified listener before sending HTTP");
    assert_eq!(error.code, 1);
    assert_eq!(
        error.message,
        "Error: Cannot verify the local Gobby daemon listener"
    );
}

#[tokio::test]
async fn default_client_accepts_the_checked_listener() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue("GET", "/test-listener", 200, json!({"ok": true}));

    let reply = context
        .client()
        .expect("valid local daemon URL")
        .request(reqwest::Method::GET, &["test-listener"], &[], None, None)
        .await
        .expect("contact checked listener");
    assert_eq!(reply.status, reqwest::StatusCode::OK);
    assert_eq!(daemon.http_request_count(), 1);
}

#[tokio::test]
async fn default_client_refuses_an_unreadable_listener_proof() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    std::fs::create_dir(home.path().join("gobby.pid")).expect("unreadable pid file fixture");
    let context = context(home.path(), daemon.url());
    daemon.enqueue("GET", "/test-listener", 200, json!({"ok": true}));

    assert_default_client_refuses(&context).await;
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn default_client_refuses_an_unclaimed_wildcard_listener() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let mut url = reqwest::Url::parse(daemon.url()).expect("mock daemon URL");
    url.set_host(Some("0.0.0.0")).expect("wildcard address");
    let context = context(home.path(), url.as_str());
    daemon.enqueue("GET", "/test-listener", 200, json!({"ok": true}));

    assert_default_client_refuses(&context).await;
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn worktree_reads_refuse_without_a_checked_daemon() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": []}));
    let context = context(home.path(), daemon.url());

    assert_unverified_listener_refusal(&context).await;
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn worktree_reads_keep_the_connection_error_when_no_listener_exists() {
    let home = tempfile::tempdir().expect("temporary home");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("allocate fixture port");
    let address = listener.local_addr().expect("fixture address");
    drop(listener);
    let context = context(home.path(), &format!("http://{address}"));

    let output = run(&context, &["worktrees", "list"]).await;
    assert_eq!(output.exit, 3);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, "daemon request failed\n");
}

#[cfg(unix)]
#[tokio::test]
async fn worktree_reads_refuse_a_listener_owned_by_another_process() {
    use gobby_core::pid_file::read_checked_daemon;
    use gobby_core::process_identity::table::listening_on;
    use std::time::Duration;

    const FIXTURE_URL: &str = "GOBBY_TEST_WORKTREE_FOREIGN_LISTENER";
    if let Ok(url) = std::env::var(FIXTURE_URL) {
        let endpoint = reqwest::Url::parse(&url).expect("valid fixture URL");
        assert_eq!(endpoint.scheme(), "http");
        assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
        let home = std::env::current_dir().expect("temporary home");
        let _claim = claim_daemon(&home);
        let identity = read_checked_daemon(&home.join("gobby.pid"))
            .expect("read fixture daemon claim")
            .expect("fixture daemon identity is checked");
        assert_eq!(identity.pid, std::process::id());
        let context = context(&home, &url);
        assert_unverified_listener_refusal(&context).await;
        assert_default_client_refuses(&context).await;
        return;
    }

    let home = tempfile::tempdir().expect("temporary home");
    let foreign = MockDaemon::start("fixture-token").await;
    let port = reqwest::Url::parse(foreign.url())
        .expect("valid fixture URL")
        .port()
        .expect("fixture URL has a port");
    assert_eq!(listening_on(port), [std::process::id()]);
    foreign.enqueue("GET", LIST, 200, json!({"worktrees": []}));
    foreign.enqueue("GET", "/test-listener", 200, json!({"ok": true}));
    let mut command = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            "worktrees_verbs::worktree_reads_refuse_a_listener_owned_by_another_process",
        ])
        .env_clear()
        .env("GOBBY_TEST_PROTECT", "1")
        .env(FIXTURE_URL, foreign.url())
        .current_dir(home.path())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .expect("worktree refusal fixture timed out")
        .expect("run worktree refusal fixture");
    assert_eq!(foreign.http_request_count(), 0);
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
    );
}

#[tokio::test]
async fn help_and_usage_match_recorded_cli_without_requests() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    for url in [daemon.url(), "invalid daemon address"] {
        let context = context(home.path(), url);
        for name in [
            "help",
            "unknown_subcommand",
            "list_unknown_option",
            "stale_unknown_option",
            "stats_unknown_option",
            "claim_unknown_option",
            "cleanup_unknown_option",
            "create_unknown_option",
            "delete_unknown_option",
            "release_unknown_option",
            "sync_unknown_option",
        ] {
            let case = golden(name);
            let output = operator_dispatch::run(&case.invocation.argv, &context).await;
            case.assert_output(output.exit, &output.stdout, &output.stderr);
        }
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn cleanup_dry_run_queries_stale_worktrees_without_mutating() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue(
        "POST",
        STALE,
        200,
        json!({
            "success": true, "result": {"stale_worktrees": [], "count": 0, "threshold_hours": 168}
        }),
    );

    let case = golden("cleanup_dry_run");
    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);

    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, STALE);
    assert_eq!(requests[0].body.as_ref(), Some(&json!({"hours": 168})));
}

#[tokio::test]
async fn cleanup_yes_sends_the_apply_request() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue(
        "POST",
        CLEANUP,
        200,
        json!({"success": true, "result": {"count": 1}}),
    );

    let case = golden("cleanup_stale");
    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);

    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, CLEANUP);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({"hours": 168, "dry_run": false}))
    );
}

#[tokio::test]
async fn release_sync_and_delete_use_the_resolved_local_worktree() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let lookup = format!("{LIST}?worktree_id={WORKTREE}");
    let cases = [
        (
            "release_own_machine",
            "release_worktree",
            json!({"worktree_id": WORKTREE}),
        ),
        (
            "sync_own_machine",
            "sync_worktree",
            json!({"worktree_id": WORKTREE, "source_branch": "synthetic-merge"}),
        ),
        (
            "delete_own_machine",
            "delete_worktree",
            json!({"worktree_id": WORKTREE, "force": false}),
        ),
    ];

    for (_, tool, _) in &cases {
        let target = format!("/api/mcp/gobby-worktrees/tools/{tool}");
        daemon.enqueue("GET", LIST, 200, json!({"worktree": row(home.path())}));
        daemon.enqueue("POST", &target, 200, json!({"success": true}));
    }
    for (name, _, _) in &cases {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(
            output.exit,
            &output.stdout.replace(WORKTREE, "@uuid:1@"),
            &output.stderr,
        );
    }

    let requests = daemon.requests();
    assert_eq!(requests.len(), 2 * cases.len());
    for ((_, tool, body), pair) in cases.iter().zip(requests.as_chunks::<2>().0) {
        assert_eq!(pair[0].target, lookup);
        assert_eq!(
            pair[1].target,
            format!("/api/mcp/gobby-worktrees/tools/{tool}")
        );
        assert_eq!(pair[1].body.as_ref(), Some(body));
    }
}

#[test]
fn delete_declined_at_confirmation_matches_the_recording() {
    use std::process::{Command, Stdio};

    let home = tempfile::tempdir().expect("temporary home");
    let binary = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &binary).expect("copy operator binary");
    let case = golden("delete_unconfirmed");
    let mut child = Command::new(binary)
        .args(&case.invocation.argv)
        .current_dir(home.path())
        .env("GOBBY_HOME", home.path())
        .env_remove("GOBBY_PANE_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start native CLI");
    child
        .stdin
        .take()
        .expect("input pipe")
        .write_all(
            case.invocation
                .stdin
                .as_deref()
                .expect("captured input")
                .as_bytes(),
        )
        .expect("decline confirmation");
    let output = child.wait_with_output().expect("collect native CLI output");
    case.assert_output(
        output.status.code().expect("exit code"),
        std::str::from_utf8(&output.stdout).expect("stdout text"),
        std::str::from_utf8(&output.stderr).expect("stderr text"),
    );
}

#[tokio::test]
async fn create_sends_the_explicit_base_and_renders_the_recorded_json() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let target = "/api/mcp/gobby-worktrees/tools/create_worktree";
    let case = golden("create_local");
    let fixture = case
        .response
        .stdout
        .replace("@uuid:1@", WORKTREE)
        .replace("@uuid:2@", PROJECT)
        .replace("@root:cwd@", "/synthetic/project");
    let reply: Value = serde_json::from_str(&fixture).expect("recorded create result");
    daemon.enqueue(
        "POST",
        target,
        200,
        json!({"success": true, "result": reply}),
    );

    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    let stdout = output
        .stdout
        .replace(WORKTREE, "@uuid:1@")
        .replace(PROJECT, "@uuid:2@")
        .replace("/synthetic/project", "@root:cwd@");
    case.assert_output(output.exit, &stdout, &output.stderr);

    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, target);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({
            "branch_name": "synthetic-cli-branch",
            "base_branch": "main",
            "project_path": home.path(),
        }))
    );
}

#[tokio::test]
async fn claim_resolves_the_session_before_looking_up_the_worktree() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let mut context = context(home.path(), daemon.url());
    context.cwd = home.path().join("indexed-subdir");
    std::fs::create_dir_all(context.cwd.join(".gobby")).expect("create index marker directory");
    std::fs::create_dir_all(home.path().join(".gobby")).expect("create project marker directory");
    std::fs::write(
        context.cwd.join(".gobby/gcode.json"),
        json!({"id": "00000000-0000-0000-0000-000000000bad"}).to_string(),
    )
    .expect("write index marker");
    std::fs::write(
        home.path().join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("write project marker");
    let target = "/api/mcp/gobby-worktrees/tools/claim_worktree";
    let case = golden("claim_own_machine");
    let session = case.invocation.argv[3].as_str();
    daemon.enqueue("GET", CLAIM_SESSION, 200, json!({"session_id": session}));
    daemon.enqueue("GET", LIST, 200, json!({"worktree": row(home.path())}));
    daemon.enqueue(
        "POST",
        target,
        200,
        json!({"success": true, "result": {"event": {"session_id": session}}}),
    );

    let mut args = case.invocation.argv.clone();
    args[3] = "#7".to_owned();
    let output = operator_dispatch::run(&args, &context).await;
    let stdout = output
        .stdout
        .replace(WORKTREE, "@uuid:1@")
        .replace(session, "@uuid:2@");
    case.assert_output(output.exit, &stdout, &output.stderr);

    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].target,
        format!("{CLAIM_SESSION}?reference=%237&project_id={PROJECT}")
    );
    assert_eq!(requests[1].target, format!("{LIST}?worktree_id={WORKTREE}"));
    assert_eq!(requests[2].target, target);
    assert_eq!(
        requests[2].body.as_ref(),
        Some(&json!({"worktree_id": WORKTREE, "session_id": session}))
    );
}

#[tokio::test]
async fn claim_stops_before_worktree_lookup_when_session_resolution_fails() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue(
        "GET",
        CLAIM_SESSION,
        200,
        json!({"error": "Session 'missing' not found"}),
    );

    let output = run(
        &context,
        &["worktrees", "claim", "unknown-worktree", "missing"],
    )
    .await;

    assert_eq!(output.exit, 1);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, "Error: Session 'missing' not found\n");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].target,
        format!("{CLAIM_SESSION}?reference=missing")
    );
}

#[tokio::test]
async fn list_and_show_match_the_recorded_worktree_projection() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let path = serde_json::to_string(&home.path().join("synthetic-worktree"))
        .expect("encode worktree path");
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": [row(home.path())]}));
    daemon.enqueue("GET", LIST, 200, json!({"worktree": row(home.path())}));
    daemon.enqueue("GET", LIST, 200, json!({"worktree": null}));
    for name in ["list_seeded", "show_seeded", "show_unknown"] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        let stdout = output
            .stdout
            .replace(WORKTREE, "@uuid:1@")
            .replace(PROJECT, "@uuid:2@")
            .replace(MACHINE, "@uuid:3@")
            .replace(SESSION, "@uuid:4@")
            .replace(TIME, "@ts:1@")
            .replace(&path, "\"@root:cwd@/synthetic-worktree\"");
        case.assert_output(
            output.exit,
            &stdout,
            &output.stderr.replace(UNKNOWN, "@uuid:1@"),
        );
    }
    let requests = daemon.requests();
    let targets: Vec<_> = requests
        .iter()
        .map(|request| request.target.as_str())
        .collect();
    assert_eq!(
        targets,
        [
            LIST,
            &format!("{LIST}?worktree_id={WORKTREE}"),
            &format!("{LIST}?worktree_id={UNKNOWN}")
        ],
    );
}

#[tokio::test]
async fn exact_show_preserves_foreign_machine_diagnostic() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let error = format!(
        "Worktree {REMOTE} belongs to machine {REMOTE_MACHINE}, not current machine {MACHINE}"
    );
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({
            "success": false,
            "owner_machine_id": REMOTE_MACHINE,
            "resource_kind": "worktree",
            "error": error,
            "resource_id": REMOTE,
            "current_machine_id": MACHINE,
            "error_code": "machine_ownership_mismatch",
        }),
    );
    let output = run(&context, &["worktrees", "show", REMOTE, "--json"]).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        format!("Error: {{\"current_machine_id\": \"{MACHINE}\", \"error\": \"{error}\", \"error_code\": \"machine_ownership_mismatch\", \"owner_machine_id\": \"{REMOTE_MACHINE}\", \"resource_id\": \"{REMOTE}\", \"resource_kind\": \"worktree\", \"success\": false}}\n"),
    );
    assert_eq!(
        daemon.requests()[0].target,
        format!("{LIST}?worktree_id={REMOTE}")
    );
}

#[tokio::test]
async fn list_and_prefix_use_the_first_fifty_but_exact_show_reaches_older_rows() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let older = row(home.path());
    let mut rows: Vec<_> = (1..=50)
        .map(|index| {
            let mut row = older.clone();
            row["id"] = json!(format!("ba110000-0000-4000-8000-{index:012}"));
            row
        })
        .collect();
    rows.push(older.clone());
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": rows}));
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": rows}));
    daemon.enqueue("GET", LIST, 200, json!({"worktree": older}));

    let list = run(&context, &["worktrees", "list", "--json"]).await;
    assert_eq!(list.exit, 0);
    let rows: Vec<Value> = serde_json::from_str(&list.stdout).expect("list rows");
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0]["id"], "ba110000-0000-4000-8000-000000000001");
    assert_eq!(rows[49]["id"], "ba110000-0000-4000-8000-000000000050");
    let prefix = run(&context, &["worktrees", "show", "a3110000"]).await;
    assert_eq!(prefix.exit, 1);
    assert_eq!(prefix.stderr, "Error: Worktree not found: a3110000\n");
    let exact = run(&context, &["worktrees", "show", WORKTREE, "--json"]).await;
    assert_eq!(exact.exit, 0);
    let shown: Value = serde_json::from_str(&exact.stdout).expect("exact worktree row");
    assert_eq!(shown["id"], WORKTREE);
}

#[tokio::test]
async fn list_resolves_project_and_sends_status_filter() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "fixture"}]),
    );
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": []}));
    let output = run(
        &context,
        &["worktrees", "list", "-p", "fixture", "-s", "stale"],
    )
    .await;
    assert_eq!(
        (output.exit, output.stdout.as_str()),
        (0, "No worktrees found.\n")
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, "/api/projects");
    let target = reqwest::Url::parse(&format!("{}{}", daemon.url(), requests[1].target))
        .expect("recorded request URL");
    assert_eq!(target.path(), LIST);
    let query: std::collections::BTreeMap<_, _> = target.query_pairs().collect();
    assert_eq!(query.get("project_id").map(AsRef::as_ref), Some(PROJECT));
    assert_eq!(query.get("status").map(AsRef::as_ref), Some("stale"));
}

#[tokio::test]
async fn worktree_list_checks_again_after_project_resolution() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let projects_reply = daemon.enqueue_held(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "fixture"}]),
    );
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": []}));
    let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            run(&context, &["worktrees", "list", "-p", "fixture"]),
            async {
                daemon
                    .wait_for_request(|request| request.target == "/api/projects")
                    .await;
                drop(claim);
                projects_reply.notify_one();
            }
        )
    })
    .await
    .expect("worktree list finished after the daemon claim was released");
    assert_eq!(daemon.http_request_count(), 1);
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: Cannot verify the local Gobby daemon listener\n"
    );
}

#[tokio::test]
async fn show_distinguishes_a_short_ref_from_an_ambiguous_ref() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let first = row(home.path());
    let mut other = first.clone();
    other["id"] = json!(UNKNOWN);
    other["branch_name"] = json!("other");
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": [first.clone()]}));
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": [first, other]}));
    daemon.enqueue("GET", LIST, 200, json!({"worktrees": []}));
    let shown = run(&context, &["worktrees", "show", "a3110000"]).await;
    assert_eq!(shown.exit, 0);
    assert!(shown.stdout.starts_with(&format!("Worktree: {WORKTREE}\n")));
    let ambiguous = run(&context, &["worktrees", "show", "a3110000"]).await;
    assert_eq!(ambiguous.exit, 1);
    assert!(ambiguous.stdout.is_empty());
    assert_eq!(
        ambiguous.stderr,
        "Ambiguous worktree reference 'a3110000' matches:\n  a3110000 (synthetic-worktree)\n  a3110000 (other)\nError: Ambiguous worktree reference: a3110000\n"
    );
    let missing = run(&context, &["worktrees", "show", "a3119999"]).await;
    assert_eq!(missing.exit, 1);
    assert_eq!(missing.stderr, "Error: Worktree not found: a3119999\n");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.target == LIST));
}

#[tokio::test]
async fn stale_and_stats_use_the_recorded_tool_contracts() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    let context = context(home.path(), daemon.url());
    daemon.enqueue(
        "POST",
        STALE,
        200,
        json!({
            "success": true, "result": {"stale_worktrees": [], "count": 0, "threshold_hours": 168}
        }),
    );
    daemon.enqueue(
        "POST",
        STATS,
        200,
        json!({
            "success": true, "result": {"project_id": PROJECT, "counts": {"active": 1}, "total": 1}
        }),
    );
    for name in ["stale_json", "stats_json"] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(
            output.exit,
            &output.stdout.replace(PROJECT, "@uuid:1@"),
            &output.stderr,
        );
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, STALE);
    assert_eq!(requests[0].body.as_ref(), Some(&json!({"hours": 168})));
    assert_eq!(requests[1].target, STATS);
    assert_eq!(
        requests[1].body.as_ref(),
        Some(&json!({"project_path": home.path()}))
    );
}
