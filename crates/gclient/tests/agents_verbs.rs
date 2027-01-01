use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::{json, Value};
use std::path::Path;

const DEFINITIONS: &str = "/api/agents/definitions";
const DEFINITION: &str = "/api/agents/definitions/synthetic-checkout-agent";
const MISSING: &str = "/api/agents/definitions/synthetic-unknown";
const DEFINITION_ID: &str = "a3110000-0000-4000-8000-000000000002";
const PROJECT_ID: &str = "00000000-0000-4000-8000-000000000e2e";
const RUNS: &str = "/api/agents/operator/runs";
const RUN_DETAIL: &str = "/api/agents/operator/run-detail";
const RUN_STATS: &str = "/api/agents/operator/run-stats";
const STEPS: &str = "/api/agents/operator/steps";
const CHECK: &str = "/api/agents/operator/check";
const EXACT_RUN: &str = "a3110000-0000-4000-8000-000000000002";
const MISSING_RUN: &str = "a3110000-0000-4000-8000-000000000099";
const SESSION_LOOKUP: &str = "/api/mcp/gobby-sessions/tools/get_session";
const SPAWN: &str = "/api/mcp/gobby-agents/tools/spawn_agent";
const STOP: &str = "/api/mcp/gobby-agents/tools/stop_agent";
const KILL: &str = "/api/mcp/gobby-agents/tools/kill_agent";
const CLEANUP: &str = "/api/agents/cleanup";
const CLEANUP_PREVIEW: &str = "/api/agents/operator/cleanup-preview";
const RUN_MASKS: [(&str, &str); 4] = [
    ("@uuid:1@", "a3110000-0000-4000-8000-000000000004"),
    ("@uuid:2@", "a3110000-0000-4000-8000-000000000001"),
    ("@uuid:3@", "eceac6f2-5a13-4b0e-992c-ff7a2d39fcc7"),
    ("@ts:1@", "2026-01-01T00:00:00+00:00"),
];

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v3_agents_{name}")).expect("recorded agents command")
}

fn context(home: &Path, daemon: &MockDaemon) -> OperatorContext {
    OperatorContext {
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        config_path: None,
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
    }
}

fn prepare_fake_daemon_home(home: &Path) -> PidFileClaim {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: fixture-token\n")
        .expect("fake bootstrap token");
    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon PID file")
        .expect("fixture daemon PID file available")
}

fn definition_item() -> Value {
    json!({
        "definition": {
            "name": "synthetic-checkout-agent",
            "description": "Synthetic agent for CLI definitions.",
            "provider": "inherit",
            "checkout_mode": "inherit",
            "surfaces": ["spawn"],
            "prompts": {"agent": "Inspect the synthetic checkout."},
            "network": "none",
            "is_local": false,
        },
        "source": "installed",
        "enabled": true,
        "db_id": DEFINITION_ID,
        "project_id": null,
        "deleted_at": null,
        "tags": ["synthetic"],
        "sources": null,
        "has_template_update": false,
    })
}

#[tokio::test]
async fn help_and_usage_errors_do_not_contact_the_daemon() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);

    for name in [
        "help",
        "runs_help",
        "unknown_subcommand",
        "runs_unknown_subcommand",
        "list_unknown_option",
        "runs_list_unknown_option",
    ] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn lifecycle_and_inspection_usage_errors_precede_daemon_access() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);

    for name in [
        "cleanup_unknown_option",
        "kill_unknown_option",
        "spawn_unknown_option",
        "spawn_missing_reasoning_effort",
        "stats_unknown_option",
        "steps_unknown_option",
        "stop_unknown_option",
    ] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn lists_installed_definitions_in_the_python_json_shape() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    daemon.enqueue(
        "GET",
        DEFINITIONS,
        200,
        json!({"status": "success", "definitions": [definition_item()], "count": 1}),
    );

    let case = golden("list_synthetic");
    let output =
        operator_dispatch::run(&case.invocation.argv, &context(home.path(), &daemon)).await;
    let stdout = output.stdout.replace(DEFINITION_ID, "@uuid:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/agents/definitions?resolved=true");
}

#[tokio::test]
async fn shows_the_named_definition_with_python_defaults_and_metadata() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    daemon.enqueue(
        "GET",
        DEFINITION,
        200,
        json!({"status": "success", "definition": definition_item()}),
    );

    let case = golden("show_synthetic");
    let output =
        operator_dispatch::run(&case.invocation.argv, &context(home.path(), &daemon)).await;
    let stdout = output.stdout.replace(DEFINITION_ID, "@uuid:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, DEFINITION);
}

#[tokio::test]
async fn missing_definition_is_a_python_command_error() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    daemon.enqueue(
        "GET",
        MISSING,
        404,
        json!({"detail": "Agent definition 'synthetic-unknown' not found"}),
    );

    let case = golden("show_unknown");
    let output =
        operator_dispatch::run(&case.invocation.argv, &context(home.path(), &daemon)).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, MISSING);
}

#[tokio::test]
async fn definition_reads_pass_the_project_and_text_lists_report_invalid_rows() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let metadata = home.path().join(".gobby");
    std::fs::create_dir(&metadata).expect("create project marker directory");
    std::fs::write(
        metadata.join("project.json"),
        json!({"id": PROJECT_ID}).to_string(),
    )
    .expect("write project marker");
    let context = context(home.path(), &daemon);
    daemon.enqueue(
        "GET",
        DEFINITIONS,
        200,
        json!({
            "status": "success",
            "definitions": [],
            "count": 0,
            "invalid_definitions": ["synthetic-broken"],
        }),
    );
    let args = ["agents".to_owned(), "list".to_owned()];
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "No agent definitions found.\n");
    assert_eq!(
        output.stderr,
        "Skipping invalid agent definition synthetic-broken\n"
    );

    daemon.enqueue(
        "GET",
        DEFINITION,
        200,
        json!({"status": "success", "definition": null}),
    );
    let case = golden("show_synthetic");
    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert!(output
        .stderr
        .starts_with("Failed to parse agent definition 'synthetic-checkout-agent'"));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let target = reqwest::Url::parse(&format!("http://example.invalid{}", requests[0].target))
        .expect("recorded list target");
    assert_eq!(target.path(), DEFINITIONS);
    let query = target
        .query_pairs()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(query.len(), 2);
    assert_eq!(query.get("resolved").map(AsRef::as_ref), Some("true"));
    assert_eq!(query.get("project_id").map(AsRef::as_ref), Some(PROJECT_ID));
    assert_eq!(
        requests[1].target,
        format!("{DEFINITION}?project_id={PROJECT_ID}")
    );
}

#[tokio::test]
async fn runs_list_resolves_the_parent_and_prints_the_frozen_full_projection() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let case = golden("runs_list_seeded");
    let parent = RUN_MASKS[1].1;
    daemon.enqueue(
        "POST",
        SESSION_LOOKUP,
        200,
        json!({"success": true, "result": {"found": true, "id": parent}}),
    );
    let unmasked = RUN_MASKS
        .iter()
        .fold(case.response.stdout.clone(), |text, (mask, value)| {
            text.replace(*mask, value)
        });
    let mut rows: Vec<Value> = serde_json::from_str(&unmasked).expect("recorded agent rows");
    rows[0].as_object_mut().expect("run object").sort_keys();
    daemon.enqueue(
        "GET",
        RUNS,
        200,
        json!({"status": "success", "count": 1, "runs": rows}),
    );

    let output =
        operator_dispatch::run(&case.invocation.argv, &context(home.path(), &daemon)).await;
    let stdout = RUN_MASKS.iter().fold(output.stdout, |text, (mask, value)| {
        text.replace(*value, mask)
    });
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, SESSION_LOOKUP);
    assert_eq!(requests[0].body, Some(json!({"session_id": parent})));
    assert_eq!(requests[1].method, "GET");
    let target = reqwest::Url::parse(&format!("http://example.invalid{}", requests[1].target))
        .expect("recorded request target");
    assert_eq!(target.path(), RUNS);
    let query: std::collections::BTreeMap<_, _> = target.query_pairs().collect();
    assert_eq!(query.len(), 2);
    assert_eq!(query.get("session_id").map(AsRef::as_ref), Some(parent));
    assert_eq!(query.get("limit").map(AsRef::as_ref), Some("20"));
}

#[tokio::test]
async fn run_show_and_status_use_exact_lookup_and_preserve_their_own_output() {
    let detail = golden("runs_show_seeded");
    let masks = [
        ("@uuid:1@", EXACT_RUN),
        RUN_MASKS[1],
        RUN_MASKS[2],
        RUN_MASKS[3],
    ];
    let unmasked = masks
        .iter()
        .fold(detail.response.stdout, |text, (mask, value)| {
            text.replace(*mask, value)
        });
    let mut row: Value = serde_json::from_str(&unmasked).expect("recorded run detail");
    row.as_object_mut().expect("run object").sort_keys();
    for (name, reference, status, body) in [
        ("runs_show_seeded", EXACT_RUN, 200, json!({"run": row})),
        ("status_seeded", EXACT_RUN, 200, json!({"run": row})),
        (
            "runs_show_unknown",
            MISSING_RUN,
            404,
            json!({"error": "Agent run not found"}),
        ),
        (
            "status_unknown",
            MISSING_RUN,
            404,
            json!({"error": "Agent run not found"}),
        ),
    ] {
        let home = tempfile::tempdir().expect("temporary home");
        let daemon = MockDaemon::start("fixture-token").await;
        let _claim = prepare_fake_daemon_home(home.path());
        daemon.enqueue("GET", RUN_DETAIL, status, body);
        let case = golden(name);
        let output =
            operator_dispatch::run(&case.invocation.argv, &context(home.path(), &daemon)).await;
        let stdout = masks.iter().fold(output.stdout, |text, (mask, value)| {
            text.replace(*value, mask)
        });
        let stderr = output.stderr.replace(reference, "@uuid:1@");
        case.assert_output(output.exit, &stdout, &stderr);
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].target,
            format!("{RUN_DETAIL}?run_ref={reference}")
        );
    }
}

#[tokio::test]
async fn run_status_prints_ambiguous_ids_and_refuses_empty_references_locally() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), &daemon);
    let mut args = ["agents", "status", "  "].map(str::to_owned);
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: Agent run reference cannot be empty\n"
    );
    assert_eq!(daemon.http_request_count(), 0);

    let _claim = prepare_fake_daemon_home(home.path());
    let second = RUN_MASKS[0].1;
    daemon.enqueue(
        "GET",
        RUN_DETAIL,
        409,
        json!({"matches": [EXACT_RUN, second]}),
    );
    args[2] = "a311".to_owned();
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        format!("Ambiguous agent run reference 'a311' matches:\n  {EXACT_RUN}\n  {second}\nError: Ambiguous agent run reference: a311\n")
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, format!("{RUN_DETAIL}?run_ref=a311"));
}

#[tokio::test]
async fn stats_resolve_the_parent_and_preserve_the_global_success_rate_denominator() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    let parent = RUN_MASKS[1].1;
    daemon.enqueue(
        "POST",
        SESSION_LOOKUP,
        200,
        json!({
            "success": true, "result": {"found": true, "id": parent},
        }),
    );
    daemon.enqueue("GET", RUN_STATS, 200, json!({"total": 1}));
    let case = golden("stats_seeded");
    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);

    daemon.enqueue(
        "GET",
        RUN_STATS,
        200,
        json!({
            "total": 3, "success": 1, "running": 0, "pending": 1,
            "error": 0, "timeout": 0, "cancelled": 0,
        }),
    );
    let args = ["agents".to_owned(), "stats".to_owned()];
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        concat!(
            "Agent Run Statistics:\n",
            "  Total Runs: 3\n",
            "  Running: 0\n",
            "  Pending: 1\n",
            "  Success: 1\n",
            "  Error: 0\n",
            "  Timeout: 0\n",
            "  Cancelled: 0\n",
            "\n  Success Rate: 33.3%\n",
        )
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].target, SESSION_LOOKUP);
    assert_eq!(requests[0].body, Some(json!({"session_id": parent})));
    assert_eq!(
        requests[1].target,
        format!("{RUN_STATS}?session_id={parent}")
    );
    assert_eq!(requests[2].target, RUN_STATS);

    daemon.enqueue(
        "GET",
        RUN_STATS,
        200,
        json!({
            "total": 0, "success": null, "running": null, "pending": null,
            "error": null, "timeout": null, "cancelled": null,
        }),
    );
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        concat!(
            "Agent Run Statistics:\n",
            "  Total Runs: 0\n",
            "  Running: None\n",
            "  Pending: None\n",
            "  Success: None\n",
            "  Error: None\n",
            "  Timeout: None\n",
            "  Cancelled: None\n",
        )
    );
}

#[tokio::test]
async fn steps_resolve_explicit_sessions_and_render_absent_and_active_instances() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    let session = RUN_MASKS[1].1;
    daemon.enqueue(
        "POST",
        SESSION_LOOKUP,
        200,
        json!({"success": true, "result": {"found": true, "id": session}}),
    );
    daemon.enqueue(
        "GET",
        STEPS,
        200,
        json!({"session_id": session, "has_instance": false}),
    );
    let recorded = golden("steps_seeded");
    let output = operator_dispatch::run(&recorded.invocation.argv, &context).await;
    recorded.assert_output(
        output.exit,
        &output.stdout.replace(session, "@uuid:1@"),
        &output.stderr,
    );

    daemon.enqueue(
        "GET",
        STEPS,
        200,
        json!({
            "session_id": session, "has_instance": true, "agent_name": "synthetic-inspector",
            "current_step": "inspect", "steps": ["inspect", "finish"],
            "exit_condition": "done", "variables": {"complete": false, "limit": 3},
        }),
    );
    let args = ["agents", "steps"].map(str::to_owned);
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        format!("Session: {session}\nAgent: synthetic-inspector\nCurrent step: inspect\nSteps: inspect, finish\nExit: done\nVariables:\n  complete = False\n  limit = 3\n")
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].target, SESSION_LOOKUP);
    assert_eq!(requests[0].body, Some(json!({"session_id": session})));
    assert_eq!(requests[1].target, format!("{STEPS}?session_id={session}"));
    assert_eq!(requests[2].target, STEPS);
}

#[tokio::test]
async fn check_reports_definition_evaluation_without_previewing_or_spawning() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    for name in ["check_synthetic", "check_unknown"] {
        let case = golden(name);
        let evaluation: Value = serde_json::from_str(&case.response.stdout).expect("evaluation");
        daemon.enqueue("GET", CHECK, 200, evaluation);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].target,
        format!("{CHECK}?name=synthetic-checkout-agent")
    );
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        format!("{CHECK}?name=synthetic-unknown")
    );
}

#[tokio::test]
async fn stop_checks_run_status_and_relays_the_resolved_run_once() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    let args = ["agents", "stop", "a311", "--yes"].map(str::to_owned);
    for (status, exit, stdout, stderr) in [
        (
            "success",
            1,
            String::new(),
            "Error: Cannot stop agent in status: success\n",
        ),
        (
            "pending",
            0,
            format!("Stopped agent run: {EXACT_RUN}\n"),
            "",
        ),
    ] {
        daemon.enqueue(
            "GET",
            RUN_DETAIL,
            200,
            json!({"run": {"id": EXACT_RUN, "status": status}}),
        );
        if status == "pending" {
            daemon.enqueue("POST", STOP, 200, json!({"success": true}));
        }
        let output = operator_dispatch::run(&args, &context).await;
        assert_eq!(output.exit, exit);
        assert_eq!(output.stdout, stdout);
        assert_eq!(output.stderr, stderr);
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    for lookup in &requests[..2] {
        assert_eq!(lookup.method, "GET");
        assert_eq!(lookup.target, format!("{RUN_DETAIL}?run_ref=a311"));
    }
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, STOP);
    assert_eq!(requests[2].body, Some(json!({"run_id": EXACT_RUN})));
}

#[tokio::test]
async fn kill_relays_signal_and_workflow_flags_independently_without_retrying() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    let cases = [
        (
            "--force",
            true,
            false,
            0,
            "Fixture process terminated\n  (process was already terminated)\n",
            "",
            json!({"success": true, "message": "Fixture process terminated", "already_dead": true}),
        ),
        (
            "--stop",
            false,
            true,
            1,
            "",
            "Error: Failed: Fixture ownership refusal\n",
            json!({"success": false, "error": "Fixture ownership refusal"}),
        ),
    ];
    for (flag, force, stop, exit, stdout, stderr, reply) in cases {
        let before = daemon.requests().len();
        daemon.enqueue(
            "GET",
            RUN_DETAIL,
            200,
            json!({"run": {"id": EXACT_RUN, "status": "running"}}),
        );
        daemon.enqueue("POST", KILL, 200, reply);
        let args = ["agents", "kill", "a311", flag, "--yes"].map(str::to_owned);
        let output = operator_dispatch::run(&args, &context).await;
        assert_eq!(output.exit, exit);
        assert_eq!(output.stdout, stdout);
        assert_eq!(output.stderr, stderr);
        let requests = daemon.requests();
        let [lookup, mutation] = &requests[before..] else {
            panic!("expected one run lookup and one mutation");
        };
        assert_eq!(lookup.method, "GET");
        assert_eq!(lookup.target, format!("{RUN_DETAIL}?run_ref=a311"));
        assert_eq!(mutation.method, "POST");
        assert_eq!(mutation.target, KILL);
        assert_eq!(
            mutation.body,
            Some(json!({"run_id": EXACT_RUN, "force": force, "stop": stop}))
        );
    }
}

#[tokio::test]
async fn declined_stop_and_kill_preserve_lookup_order_and_send_no_mutation() {
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};

    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let program = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &program).expect("copy operator client");

    for (command, exit, requests, prompt, stderr) in [
        (
            "stop",
            1,
            0,
            "Are you sure you want to stop this agent run? [y/N]: ",
            "Aborted!\n",
        ),
        ("kill", 0, 1, "Kill agent a3110000-000? [y/N]: ", ""),
    ] {
        if command == "kill" {
            daemon.enqueue("GET", RUN_DETAIL, 200, json!({"run": {"id": EXACT_RUN}}));
        }
        let mut child = Command::new(&program)
            .args(["agents", command, "a311"])
            .env_clear()
            .env("GOBBY_HOME", home.path())
            .env("GOBBY_NATIVE_BIN_DIR", home.path().join("bin"))
            .env("GOBBY_DAEMON_URL", daemon.url())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("run operator client");
        let mut stdin = child.stdin.take().expect("operator input pipe");
        stdin.write_all(b"n\n").await.expect("decline confirmation");
        drop(stdin);
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
                .await
                .expect("operator exits")
                .expect("operator output");
        assert_eq!(output.status.code(), Some(exit));
        assert_eq!(output.stdout, prompt.as_bytes());
        assert_eq!(output.stderr, stderr.as_bytes());
        assert_eq!(daemon.http_request_count(), requests);
    }
    let requests = daemon.requests();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, format!("{RUN_DETAIL}?run_ref=a311"));
}

#[tokio::test]
async fn cleanup_preview_reads_without_mutating_and_cleanup_posts_once() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = prepare_fake_daemon_home(home.path());
    let context = context(home.path(), &daemon);
    let timestamp = "2026-12-30 09:00:00+00:00";
    daemon.enqueue(
        "GET",
        CLEANUP_PREVIEW,
        200,
        json!({
            "running_count": 6,
            "pending_count": 1,
            "running": (0..5).map(|i| json!({"id": format!("fixture-running-{i}"), "started_at": timestamp})).collect::<Vec<_>>(),
            "pending": [{"id": "fixture-pending", "created_at": timestamp}],
        }),
    );
    let args = ["agents", "cleanup", "-d", "-t", "-1"].map(str::to_owned);
    let output = operator_dispatch::run(&args, &context).await;
    let running = (0..5)
        .map(|i| format!("  fixture-running-{i}: started {timestamp}\n"))
        .collect::<String>();
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        format!("Stale running runs (>-1m): 6\n{running}Stale pending runs (>60m): 1\n  fixture-pending: created {timestamp}\n")
    );
    assert!(output.stderr.is_empty());
    let request = daemon.requests();
    assert_eq!(request.len(), 1);
    assert_eq!(request[0].method, "GET");
    assert_eq!(
        request[0].target,
        format!("{CLEANUP_PREVIEW}?timeout_minutes=-1")
    );
    assert!(request[0].body.is_none());

    daemon.enqueue("POST", CLEANUP, 200, json!({"run_ids": [EXACT_RUN]}));
    let args = ["agents", "cleanup", "--timeout", "17"].map(str::to_owned);
    let output = operator_dispatch::run(&args, &context).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "Cleaned up 1 stale agent runs.\n");
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, CLEANUP);
    assert_eq!(requests[1].body, Some(json!({"timeout_minutes": 17})));
}

#[tokio::test]
async fn spawn_passes_the_resolved_parent_and_reports_the_upstream_outcome() {
    let parent = RUN_MASKS[1].1;
    let run = RUN_MASKS[0].1;
    let child = "a3110000-0000-4000-8000-000000000005";
    let args = [
        "agents",
        "spawn",
        "Inspect the fixture",
        "--session",
        "#12",
        "--workflow",
        "synthetic-workflow",
        "--task",
        "#42",
        "--no-claim",
        "--provider",
        "codex",
        "--model",
        "synthetic-model",
        "--network",
        "none",
        "--reasoning-effort",
        "high",
        "--reasoning-required",
        "--timeout",
        "12.5",
    ]
    .map(str::to_owned);
    let cases = [
        (
            json!({"success": true, "result": {
                "run_id": run, "child_session_id": child, "status": "pending",
                "reasoning": {"message": "Synthetic reasoning response"},
            }}),
            0,
            format!("Started agent run: {run}\n  Child session: {child}\n  Status: pending\n  Reasoning: Synthetic reasoning response\n"),
            "",
        ),
        (
            json!({"success": false, "error": "Synthetic launch refused"}),
            1,
            String::new(),
            "Failed to start agent: Synthetic launch refused\n",
        ),
    ];
    for (reply, exit, stdout, stderr) in cases {
        let home = tempfile::tempdir().expect("temporary home");
        let daemon = MockDaemon::start("fixture-token").await;
        let _claim = prepare_fake_daemon_home(home.path());
        daemon.enqueue(
            "POST",
            SESSION_LOOKUP,
            200,
            json!({
                "success": true, "result": {"found": true, "id": parent},
            }),
        );
        daemon.enqueue("POST", SPAWN, 200, reply);

        let output = operator_dispatch::run(&args, &context(home.path(), &daemon)).await;
        assert_eq!(output.exit, exit);
        assert_eq!(output.stdout, stdout);
        assert_eq!(output.stderr, stderr);
        let requests = daemon.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, SESSION_LOOKUP);
        assert_eq!(requests[0].body, Some(json!({"session_id": "#12"})));
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].target, SPAWN);
        assert_eq!(
            requests[1].body,
            Some(json!({
                "prompt": "Inspect the fixture",
                "parent_session_id": parent,
                "provider": "codex",
                "timeout": 12.5,
                "claim": false,
                "workflow": "synthetic-workflow",
                "task_id": "#42",
                "model": "synthetic-model",
                "network": "none",
                "reasoning_effort": "high",
                "reasoning_required": true,
            }))
        );
    }
}
