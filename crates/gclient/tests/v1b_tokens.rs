//! Operator token ledger and quota contract replay against a loopback daemon.

use std::process::Output;

use serde_json::{json, Value};

use super::config_verb::OperatorProgram;
use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

const TOKEN: &str = "tokens-fixture-operator";
const LEDGER: &str = "/api/admin/usage/ledger";
const TASK_LOOKUP: &str = "/api/mcp/gobby-tasks/tools/get_task";

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v1b_tokens_{name}")).expect("read token CLI golden")
}

async fn run(daemon: &MockDaemon, args: &[&str]) -> Output {
    OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), args)
        .await
}

async fn replay(daemon: &MockDaemon, golden: &CliGolden) -> Output {
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    run(daemon, &args).await
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).expect("UTF-8 stderr")
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("UTF-8 stdout")
}

fn assert_golden(golden: &CliGolden, output: &Output) {
    golden.assert_output(
        output.status.code().expect("normal exit"),
        stdout(output),
        stderr(output),
    );
}

fn recorded_body(source: &str) -> Value {
    let mut recording: Value = serde_json::from_str(source).expect("read HTTP recording");
    assert_eq!(recording["response"]["status"], 200);
    let body = recording["response"]["body"].take();
    assert!(body.is_object());
    body
}

#[tokio::test]
async fn help_and_usage_match_existing_cli_goldens_without_requests() {
    let daemon = MockDaemon::start(TOKEN).await;
    for name in [
        "help",
        "unknown_subcommand",
        "ledger_no_scope",
        "quota_unknown_option",
    ] {
        let golden = golden(name);
        assert_golden(&golden, &replay(&daemon, &golden).await);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn stats_unknown_option_replays_without_requests() {
    let daemon = MockDaemon::start(TOKEN).await;
    let golden = golden("stats_unknown_option");
    assert_golden(&golden, &replay(&daemon, &golden).await);
    assert!(daemon.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn audit_replays_scope_goldens_and_forwards_the_explicit_repair_flag() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let home = tempfile::tempdir().expect("temporary operator home");
    let operator = home.path().join("gobby");
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &operator).expect("copy operator binary");
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).expect("temporary native binary directory");
    let daemon = bin.join("gdaemon");
    std::fs::write(
        &daemon,
        r#"#!/bin/sh
case "$#:$*" in
    '2:token-ledger-audit --all')
        printf '%s\n' 'audited=0 stale=0 missing=0' ;;
    '6:token-ledger-audit --session #7 --project Token Project --fix')
        printf '%s\n' 'audited=1 stale=1 missing=0 repaired=1' ;;
    *) exit 7 ;;
esac
"#,
    )
    .expect("write native audit fixture");
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755))
        .expect("make native audit fixture executable");

    let run = |arguments: &[&str]| {
        Command::new(&operator)
            .args(arguments)
            .current_dir(home.path())
            .env_clear()
            .env("GOBBY_HOME", home.path())
            .env("GOBBY_NATIVE_BIN_DIR", &bin)
            .output()
            .expect("run audit")
    };
    for name in ["audit_no_scope", "audit_all"] {
        let golden = golden(name);
        let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
        assert_golden(&golden, &run(&args));
    }
    let fixed = run(&[
        "tokens",
        "audit",
        "--session",
        "#7",
        "--project",
        "Token Project",
        "--fix",
    ]);
    assert!(
        fixed.status.success(),
        "the native child received the repair scope"
    );
    assert_eq!(stdout(&fixed), "audited=1 stale=1 missing=0 repaired=1\n");
    assert!(fixed.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn stats_renders_the_native_read_and_forwards_the_project_as_one_argument() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let home = tempfile::tempdir().expect("temporary operator home");
    let operator = home.path().join("gobby");
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &operator).expect("copy operator binary");
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).expect("temporary native binary directory");
    let daemon = bin.join("gdaemon");
    std::fs::write(
        &daemon,
        r#"#!/bin/sh
case "$#:$1:$2:$3" in
    '1:token-ledger-stats::')
        printf '%s\n' '{"rows":0,"input_tokens":0,"output_tokens":0,"cache_creation_tokens":0,"cache_read_tokens":0,"sessions":0}' ;;
    '3:token-ledger-stats:--project:Token Project')
        printf '%s\n' '{"rows":3,"input_tokens":12,"output_tokens":9,"cache_creation_tokens":6,"cache_read_tokens":4,"sessions":2}' ;;
    *) exit 7 ;;
esac
"#,
    )
    .expect("write native stats fixture");
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755))
        .expect("make native stats fixture executable");

    let run = |arguments: &[&str]| {
        Command::new(&operator)
            .args(arguments)
            .current_dir(home.path())
            .env_clear()
            .env("GOBBY_HOME", home.path())
            .env("GOBBY_NATIVE_BIN_DIR", &bin)
            .output()
            .expect("run stats")
    };
    let golden = golden("stats");
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    assert_golden(&golden, &run(&args));
    let scoped = run(&["tokens", "stats", "--project", "Token Project"]);
    assert_eq!(scoped.status.code(), Some(0));
    assert_eq!(
        stdout(&scoped),
        "rows=3\ntotals: in=12 out=9 cache_write=6 cache_read=4\nsessions=2\n"
    );
    assert!(scoped.stderr.is_empty());
}

#[tokio::test]
async fn quota_replays_the_unknown_provider_golden() {
    let daemon = MockDaemon::start(TOKEN).await;
    let golden = golden("quota_unknown_provider");
    let provider = &golden.invocation.argv[2];
    let mut answer = recorded_body(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_empty.json"
    ));
    answer["provider"] = json!(provider);
    answer["reason"] = json!(format!("no {provider} quota observation"));
    let path = format!("/api/providers/{provider}/usage");
    daemon.enqueue("GET", &path, 200, answer);
    assert_golden(&golden, &replay(&daemon, &golden).await);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, path);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer tokens-fixture-operator")
    );
}

#[tokio::test]
async fn quota_uses_default_provider_order_and_stops_at_a_redacted_refusal() {
    let daemon = MockDaemon::start(TOKEN).await;
    let path = "/api/providers/claude/usage";
    daemon.enqueue("GET", path, 500, json!({"detail": "fixture-private"}));

    let output = run(&daemon, &["tokens", "quota"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "Error: claude: daemon returned HTTP 500\n");
    assert!(stdout(&output).is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, path);
}

#[tokio::test]
async fn ledger_replays_the_absent_task_golden_without_a_ledger_read() {
    let daemon = MockDaemon::start(TOKEN).await;
    let golden = golden("ledger_absent_task");
    let task = &golden.invocation.argv[3];
    daemon.enqueue(
        "POST",
        TASK_LOOKUP,
        200,
        json!({"success": false, "result": {"found": false, "error": "task not found"}}),
    );

    let output = replay(&daemon, &golden).await;
    assert_eq!(output.status.code(), Some(golden.response.exit));
    assert_eq!(stdout(&output), golden.response.stdout);
    assert_eq!(
        stderr(&output),
        golden.response.stderr.replace("@uuid:1@", task)
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, TASK_LOOKUP);
    assert_eq!(
        requests[0].body.as_ref().expect("lookup body")["task_id"],
        *task
    );
}

#[tokio::test]
async fn ledger_pages_the_resolved_task_and_preserves_recorded_json_fields() {
    let daemon = MockDaemon::start(TOKEN).await;
    let page = recorded_body(include_str!(
        "../../../tests/contracts/v3/obs_usage_ledger_task.json"
    ));
    let task_id = page["scope"]["task_id"].as_str().expect("recorded task id");
    daemon.enqueue(
        "POST",
        TASK_LOOKUP,
        200,
        json!({"success": true, "result": {"id": task_id}}),
    );
    daemon.enqueue("GET", LEDGER, 200, page.clone());

    let output = run(
        &daemon,
        &[
            "tokens",
            "ledger",
            "--task",
            task_id,
            "--cursor",
            "cursor+/=",
            "--limit",
            "2",
            "--json",
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stderr(&output).is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(stdout(&output)).expect("ledger output JSON"),
        page
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, TASK_LOOKUP);
    let (path, query) = requests[1].target.split_once('?').expect("ledger query");
    assert_eq!(path, LEDGER);
    let mut query: Vec<_> = query.split('&').collect();
    query.sort_unstable();
    assert_eq!(
        query,
        [
            "cursor=cursor%2B%2F%3D",
            "limit=2",
            &format!("task_id={task_id}")
        ]
    );
}
