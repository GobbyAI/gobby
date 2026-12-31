use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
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
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
    }
}

fn fake_bootstrap(home: &Path) {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: fixture-token\n")
        .expect("fake bootstrap token");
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
        fake_bootstrap(home.path());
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

    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
    fake_bootstrap(home.path());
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
        fake_bootstrap(home.path());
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
