use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::OperatorOutput,
    operator_dispatch::{self, OperatorContext},
};
use serde_json::{json, Value};
use std::path::Path;

const LIST: &str = "/api/source-control/worktrees/operator";
const STALE: &str = "/api/mcp/gobby-worktrees/tools/detect_stale_worktrees";
const STATS: &str = "/api/mcp/gobby-worktrees/tools/get_worktree_stats";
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

fn context(home: &Path, daemon: &MockDaemon) -> OperatorContext {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: fixture-token\n")
        .expect("fake bootstrap token");
    OperatorContext {
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
    }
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

#[tokio::test]
async fn help_and_usage_match_recorded_cli_without_requests() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);
    for name in [
        "help",
        "unknown_subcommand",
        "list_unknown_option",
        "stale_unknown_option",
        "stats_unknown_option",
    ] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn list_and_show_match_the_recorded_worktree_projection() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);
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
    let context = context(home.path(), &daemon);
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
    let context = context(home.path(), &daemon);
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
    let context = context(home.path(), &daemon);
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
async fn show_distinguishes_a_short_ref_from_an_ambiguous_ref() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);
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
    let context = context(home.path(), &daemon);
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
