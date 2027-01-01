//! Replay existing CLI recordings with the native Plans MCP envelope.

use serde_json::{json, Value};
use std::path::Path;
use tempfile::TempDir;

use super::{run, run_with_client, OperatorClient, OperatorContext};
use crate::command::operator::cli_golden::CliGolden;
use crate::mock_daemon::MockDaemon;

const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const PLAN: &str = "c2000000-0000-4000-8000-000000000004";
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const LIST: &str = "/api/mcp/gobby-plans/tools/list_plans";
const GET: &str = "/api/mcp/gobby-plans/tools/get_plan";
const ARCHIVE: &str = "/api/mcp/gobby-plans/tools/archive_plan";
const CREATE: &str = "/api/mcp/gobby-plans/tools/create_plan";
const VALIDATE: &str = "/api/mcp/gobby-plans/tools/validate_plan";
const REVIEW_EVIDENCE: &str = "/api/mcp/gobby-plans/tools/list_plan_review_evidence";
const VALIDATION_ROOT: &str = "/fixture/checkout";

fn strategy() -> Value {
    json!({
        "id": PLAN,
        "project_id": PROJECT,
        "plan_id": "cli-v2-strategy",
        "plan_path": ".gobby/plans/cli-v2-strategy.md",
        "plan_hash": null,
        "plan_kind": "strategy",
        "state": "active",
        "root_task_ref": "1",
        "created_at": CREATED,
        "updated_at": CREATED,
        "archived_at": null,
    })
}

fn archived() -> Value {
    let mut plan = strategy();
    plan["id"] = json!("c2000000-0000-4000-8000-000000000005");
    plan["plan_id"] = json!("cli-v2-archived");
    plan["plan_path"] = json!(".gobby/plans/completed/cli-v2-archived.md");
    plan["state"] = json!("archived");
    plan["archived_at"] = json!(CREATED);
    plan
}

fn checkout_context(directory: &Path, daemon: &MockDaemon) -> OperatorContext {
    let marker = directory.join(".gobby");
    std::fs::create_dir(&marker).expect("project marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT, "name": "synthetic"}).to_string(),
    )
    .expect("synthetic project marker");
    std::fs::write(directory.join("README.md"), "# Example checkout\n").expect("checkout README");
    OperatorContext {
        config_path: None,
        cwd: directory.to_owned(),
        gobby_home: directory.join("home"),
        bin_dir: directory.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
        cargo_target_dir: None,
    }
}

async fn replay(name: &str, call: Option<(&str, Value, Value)>) -> usize {
    let golden = CliGolden::load(name).expect("recorded Plans CLI case");
    let daemon = MockDaemon::start("operator").await;
    if let Some((path, _, response)) = &call {
        daemon.enqueue("POST", path, 200, response.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let directory = TempDir::new().expect("isolated cwd");
    let context = checkout_context(directory.path(), &daemon);
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and args");
    assert_eq!(group, "plans");
    let output = if call.is_some() {
        run_with_client(group, arguments, &context, &client).await
    } else {
        run(&golden.invocation.argv, &context).await
    };
    let stdout = output
        .stdout
        .replace(PLAN, "@uuid:1@")
        .replace(PROJECT, "@uuid:2@")
        .replace(CREATED, "@ts:1@");
    let stdout = stdout.replace(VALIDATION_ROOT, "@root:cwd@");
    let stderr = output
        .stderr
        .replace(VALIDATION_ROOT, "@root:cwd@")
        .replace(PROJECT, "@uuid:1@");
    golden.assert_output(output.exit, &stdout, &stderr);
    let requests = daemon.requests();
    if let (Some((path, mut arguments, _)), Some(request)) = (call, requests.first()) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, path);
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
        if path == VALIDATE {
            let file = arguments["plan_file"]
                .as_str()
                .expect("relative fixture path");
            arguments["plan_file"] = json!(context.cwd.join(file));
        }
        if matches!(path, VALIDATE | REVIEW_EVIDENCE) {
            assert_eq!(request.project_id.as_deref(), Some(PROJECT));
        }
        assert_eq!(request.body.as_ref(), Some(&arguments));
    }
    requests.len()
}

#[tokio::test]
async fn plans_group_help_and_unknown_subcommand_match_recorded_cli() {
    assert_eq!(replay("cli_v2_plans_help", None).await, 0);
    assert_eq!(replay("cli_v2_plans_unknown_subcommand", None).await, 0);
}

#[tokio::test]
async fn plans_list_seeded_and_archived_match_recorded_cli() {
    for (name, arguments, plans) in [
        (
            "cli_v2_plans_list_seeded",
            json!({"project": PROJECT}),
            vec![archived(), strategy()],
        ),
        (
            "cli_v2_plans_list_archived",
            json!({"state": "archived", "project": PROJECT}),
            vec![archived()],
        ),
    ] {
        let requests = replay(
            name,
            Some((
                LIST,
                arguments,
                json!({"success": true, "result": {"ok": true, "count": plans.len(), "plans": plans}}),
            )),
        )
        .await;
        assert_eq!(requests, 1, "{name}: request count");
    }
}

#[tokio::test]
async fn plans_list_invalid_state_matches_recorded_cli() {
    assert_eq!(replay("cli_v2_plans_list_bad_state", None).await, 0);
}

#[tokio::test]
async fn plans_show_strategy_matches_recorded_cli() {
    let requests = replay(
        "cli_v2_plans_show_strategy",
        Some((
            GET,
            json!({"plan_id_or_ref": "cli-v2-strategy", "project": PROJECT}),
            json!({"success": true, "result": {"ok": true, "plan": strategy()}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_show_absent_matches_recorded_cli() {
    let requests = replay(
        "cli_v2_plans_show_absent",
        Some((
            GET,
            json!({"plan_id_or_ref": "cli-v2-absent", "project": PROJECT}),
            json!({"success": false, "ok": false, "error": "plan_not_found", "message": "plan not found: cli-v2-absent"}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_review_runs_stays_local_and_matches_recorded_cli() {
    assert_eq!(replay("cli_v2_plans_review_runs_task_ref", None).await, 0);
    assert_eq!(
        replay("cli_v2_plans_review_runs_missing_ref", None).await,
        0
    );
}

#[tokio::test]
async fn plans_archive_help_matches_recorded_cli_without_requests() {
    assert_eq!(replay("cli_v2_plans_archive_help", None).await, 0);
}

#[tokio::test]
async fn plans_archive_absent_matches_recorded_cli() {
    let requests = replay(
        "cli_v2_plans_archive_absent",
        Some((
            ARCHIVE,
            json!({"plan_id": "cli-v2-absent", "project": PROJECT}),
            json!({"success": false, "ok": false, "error": "plan_not_found", "message": "plan not found: cli-v2-absent"}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_archive_strategy_passes_reason_and_project() {
    let mut plan = archived();
    plan["plan_id"] = json!("cli-v2-archive");
    plan["plan_path"] = json!(".gobby/plans/completed/cli-v2-archive.md");
    let requests = replay(
        "cli_v2_plans_archive_strategy",
        Some((
            ARCHIVE,
            json!({"plan_id": "cli-v2-archive", "reason": "Superseded", "project": "cli_v2_plans_archive_strategy"}),
            json!({"success": true, "result": {"ok": true, "plan": plan}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_register_help_matches_recorded_cli() {
    assert_eq!(replay("cli_v2_plans_register_help", None).await, 0);
}

#[tokio::test]
async fn plans_register_missing_file_stops_before_network() {
    assert_eq!(replay("cli_v2_plans_register_missing_file", None).await, 0);
}

#[tokio::test]
async fn plans_register_readme_passes_explicit_metadata_and_project() {
    let requests = replay(
        "cli_v2_plans_register_readme",
        Some((
            CREATE,
            json!({"plan_id": "cli-v2-readme", "plan_path": "README.md", "plan_kind": "strategy",
                "root_task_ref": "#1", "project": PROJECT}),
            json!({"success": true, "result": {"ok": true,
                "plan": {"plan_id": "cli-v2-readme", "state": "active"}}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_validate_help_matches_recorded_cli() {
    assert_eq!(replay("cli_v2_plans_validate_help", None).await, 0);
}

#[tokio::test]
async fn plans_validate_success_renders_phases_and_symbol_warning() {
    let warning = format!("No code index is available for project {PROJECT}");
    let requests = replay(
        "cli_v2_plans_validate_plan_fixture",
        Some((
            VALIDATE,
            json!({"plan_file": "cli-fixture-plan.md", "mode": "standard"}),
            json!({"success": true, "result": {
                "valid": true, "path": format!("{VALIDATION_ROOT}/cli-fixture-plan.md"),
                "phase_count": 1, "phases": {"1": "Setup"}, "warnings": [],
                "symbol_validation": {"status": "skipped", "issues": [
                    {"message": warning, "blocking": false}
                ]}
            }}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_validate_missing_file_renders_the_registry_error() {
    let requests = replay(
        "cli_v2_plans_validate_missing_file",
        Some((
            VALIDATE,
            json!({"plan_file": "cli-v2-absent.md", "mode": "standard"}),
            json!({"success": true, "result": {"valid": false,
                "errors": [format!("Plan file not found: {VALIDATION_ROOT}/cli-v2-absent.md")],
                "warnings": []}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_validate_readme_reports_errors_and_warnings() {
    let message = "implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels";
    let requests = replay(
        "cli_v2_plans_validate_readme",
        Some((
            VALIDATE,
            json!({"plan_file": "README.md", "mode": "standard"}),
            json!({"success": true, "result": {
                "valid": false, "errors": [message], "warnings": [message]
            }}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_validate_explicit_checkout_keeps_plan_relative_and_omits_project_header() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let directory = TempDir::new().expect("isolated cwd");
    let context = checkout_context(directory.path(), &daemon);
    let selected = directory.path().join("other-checkout");
    std::fs::create_dir(&selected).expect("selected checkout");
    let path = selected.join("plan.md");
    daemon.enqueue(
        "POST",
        VALIDATE,
        200,
        json!({"success": true, "result": {
            "valid": true, "path": path, "phase_count": 0, "phases": {}, "warnings": []
        }}),
    );
    let arguments = [
        "validate",
        "--project",
        "other-checkout",
        "--mode",
        "expansion",
        "plan.md",
    ]
    .map(str::to_owned);
    let output = run_with_client("plans", &arguments, &context, &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("Plan: {}\nPhases: 0\n", path.display())
    );
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, VALIDATE);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(requests[0].project_id, None);
    assert_eq!(
        requests[0].body,
        Some(json!({"plan_file": "plan.md", "mode": "expansion", "project": selected}))
    );
}

#[tokio::test]
async fn plans_review_evidence_empty_matches_recorded_cli() {
    let requests = replay(
        "cli_v2_plans_review_evidence_empty",
        Some((
            REVIEW_EVIDENCE,
            json!({"live": false, "limit": 50}),
            json!({"success": true, "result": {"evidence": []}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_review_evidence_json_matches_recorded_cli() {
    let requests = replay(
        "cli_v2_plans_review_evidence_json",
        Some((
            REVIEW_EVIDENCE,
            json!({"live": false, "limit": 50}),
            json!({"success": true, "result": {"evidence": []}}),
        )),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn plans_review_evidence_rejects_bad_limit_before_network() {
    assert_eq!(
        replay("cli_v2_plans_review_evidence_bad_limit", None).await,
        0
    );
}

#[tokio::test]
async fn plans_review_evidence_renders_one_row_in_table_and_json() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let directory = TempDir::new().expect("isolated cwd");
    let context = checkout_context(directory.path(), &daemon);
    let evidence = json!({"evidence": [{
        "evidence_id": PLAN,
        "plan_path": "example.md",
        "round": 2,
        "binding_kind": "session",
        "session_id": "c2000000-0000-4000-8000-000000000005",
        "task_id": null,
        "stage": null,
        "state": "live",
        "lease_expires_at": null,
        "manifest_state": "ready",
        "lesson_mint_status": null,
        "created_at": CREATED
    }]});
    let expected_arguments = json!({"plan_path": "example.md", "live": true, "limit": 1});
    for as_json in [false, true] {
        daemon.enqueue(
            "POST",
            REVIEW_EVIDENCE,
            200,
            json!({"success": true, "result": &evidence}),
        );
        let mut arguments = vec![
            "review-evidence",
            "--plan",
            "example.md",
            "--open",
            "--limit",
            "1",
        ];
        if as_json {
            arguments.push("--json");
        }
        let arguments = arguments.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let output = run_with_client("plans", &arguments, &context, &client).await;
        assert_eq!(output.exit, 0, "{}", output.stderr);
        assert!(output.stderr.is_empty());
        if as_json {
            let actual: Value = serde_json::from_str(&output.stdout).expect("JSON evidence");
            assert_eq!(actual, evidence);
        } else {
            let expected = concat!(
                "Evidence  Plan        Round  Binding  State  Lease  Manifest  Lesson  Created            \n",
                "--------  ----------  -----  -------  -----  -----  --------  ------  -------------------\n",
                "c2000000  example.md  2      session  live   -      ready     -       2026-01-01T00:00:00\n",
            );
            assert_eq!(output.stdout, expected);
        }
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, REVIEW_EVIDENCE);
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
        assert_eq!(request.project_id.as_deref(), Some(PROJECT));
        assert_eq!(request.body.as_ref(), Some(&expected_arguments));
    }
}
