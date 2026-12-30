//! Replay existing CLI recordings with the native Plans MCP envelope.

use serde_json::{json, Value};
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

async fn replay(name: &str, call: Option<(&str, Value, Value)>) {
    let golden = CliGolden::load(name).expect("recorded Plans CLI case");
    let daemon = MockDaemon::start("operator").await;
    if let Some((path, _, response)) = &call {
        daemon.enqueue("POST", path, 200, response.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let directory = TempDir::new().expect("isolated cwd");
    let marker = directory.path().join(".gobby");
    std::fs::create_dir(&marker).expect("project marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT, "name": "synthetic"}).to_string(),
    )
    .expect("synthetic project marker");
    let context = OperatorContext {
        cwd: directory.path().to_owned(),
        gobby_home: directory.path().join("home"),
        bin_dir: directory.path().join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
        cargo_target_dir: None,
    };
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
    golden.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    if let Some((path, arguments, _)) = call {
        assert_eq!(requests.len(), 1, "{name}: request count");
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, path);
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
        assert_eq!(request.body.as_ref(), Some(&arguments));
    } else {
        assert!(requests.is_empty(), "{name}: unexpected daemon request");
    }
}

#[tokio::test]
async fn plans_group_help_and_unknown_subcommand_match_recorded_cli() {
    replay("cli_v2_plans_help", None).await;
    replay("cli_v2_plans_unknown_subcommand", None).await;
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
        replay(
            name,
            Some((
                LIST,
                arguments,
                json!({"success": true, "result": {"ok": true, "count": plans.len(), "plans": plans}}),
            )),
        )
        .await;
    }
}

#[tokio::test]
async fn plans_list_invalid_state_matches_recorded_cli() {
    replay("cli_v2_plans_list_bad_state", None).await;
}

#[tokio::test]
async fn plans_show_strategy_matches_recorded_cli() {
    replay(
        "cli_v2_plans_show_strategy",
        Some((
            GET,
            json!({"plan_id_or_ref": "cli-v2-strategy", "project": PROJECT}),
            json!({"success": true, "result": {"ok": true, "plan": strategy()}}),
        )),
    )
    .await;
}

#[tokio::test]
async fn plans_show_absent_matches_recorded_cli() {
    replay(
        "cli_v2_plans_show_absent",
        Some((
            GET,
            json!({"plan_id_or_ref": "cli-v2-absent", "project": PROJECT}),
            json!({"success": false, "ok": false, "error": "plan_not_found", "message": "plan not found: cli-v2-absent"}),
        )),
    )
    .await;
}

#[tokio::test]
async fn plans_review_runs_stays_local_and_matches_recorded_cli() {
    replay("cli_v2_plans_review_runs_task_ref", None).await;
    replay("cli_v2_plans_review_runs_missing_ref", None).await;
}

#[tokio::test]
async fn plans_archive_help_matches_recorded_cli_without_requests() {
    replay("cli_v2_plans_archive_help", None).await;
}

#[tokio::test]
async fn plans_archive_absent_matches_recorded_cli() {
    replay(
        "cli_v2_plans_archive_absent",
        Some((
            ARCHIVE,
            json!({"plan_id": "cli-v2-absent", "project": PROJECT}),
            json!({"success": false, "ok": false, "error": "plan_not_found", "message": "plan not found: cli-v2-absent"}),
        )),
    )
    .await;
}

#[tokio::test]
async fn plans_archive_strategy_passes_reason_and_project() {
    let mut plan = archived();
    plan["plan_id"] = json!("cli-v2-archive");
    plan["plan_path"] = json!(".gobby/plans/completed/cli-v2-archive.md");
    replay(
        "cli_v2_plans_archive_strategy",
        Some((
            ARCHIVE,
            json!({"plan_id": "cli-v2-archive", "reason": "Superseded", "project": "cli_v2_plans_archive_strategy"}),
            json!({"success": true, "result": {"ok": true, "plan": plan}}),
        )),
    )
    .await;
}
