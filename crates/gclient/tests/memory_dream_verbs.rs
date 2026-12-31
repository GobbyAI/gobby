use crate::config_verb::{text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use crate::sessions_verbs::cli_golden::CliGolden;
use serde_json::json;

const TOKEN: &str = "memory-dream-fixture-operator";
const RUN: &str = "b4440000-0000-4000-8000-000000000005";
const MISSING: &str = "b4440000-0000-4000-8000-000000000099";
const PROJECT: &str = "b4440000-0000-4000-8000-000000000006";
const CHILD: &str = "b4440000-0000-4000-8000-000000000007";
const DREAM: &str = "/memory/dream";

async fn replay(daemon: &MockDaemon, name: &str) {
    let golden = CliGolden::load(name).expect("memory dream golden");
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), &args)
        .await;
    let stdout = text(&output.stdout)
        .replace(RUN, "@uuid:1@")
        .replace(PROJECT, "@uuid:2@")
        .replace(CHILD, "@uuid:3@");
    let stderr = text(&output.stderr).replace(MISSING, "@uuid:1@");
    golden.assert_output(
        output.status.code().expect("command exit code"),
        &stdout,
        &stderr,
    );
}

#[tokio::test]
async fn dream_help_and_usage_errors_are_local() {
    let daemon = MockDaemon::start(TOKEN).await;
    for name in [
        "cli_v4_memory_dream_help",
        "cli_v4_memory_dream_unknown_subcommand",
        "cli_v4_memory_dream_status_unknown_option",
        "cli_v4_memory_dream_revert_unknown_option",
    ] {
        replay(&daemon, name).await;
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn dream_dry_run_posts_options_and_polls_for_the_completed_run() {
    let daemon = MockDaemon::start(TOKEN).await;
    let run_route = format!("{DREAM}/{RUN}");
    daemon.enqueue("POST", DREAM, 200, json!({"success": true, "run_id": RUN}));
    daemon.enqueue(
        "GET",
        &run_route,
        200,
        json!({
            "success": true,
            "run": {
                "id": RUN, "status": "completed",
                "summary": {"targets": 1, "completed": 1, "failed": 0, "mutations": 0},
                "plan": {"aggregate": true, "runs": [
                    {"success": true, "project_id": PROJECT, "mutations": 0, "run_id": CHILD}
                ]}
            }
        }),
    );

    replay(&daemon, "cli_v4_memory_dream_unsupported_prompt_syntax").await;

    let requests = daemon.requests();
    let [trigger, poll] = requests.as_slice() else {
        panic!("expected one dream trigger and one poll: {requests:?}");
    };
    assert_eq!(trigger.method, "POST");
    assert_eq!(trigger.target, DREAM);
    assert_eq!(
        trigger.body,
        Some(json!({
            "dry_run": true, "skip_consolidation": false, "memory_type": null, "full_sweep": true
        }))
    );
    assert_eq!(poll.method, "GET");
    assert_eq!(poll.target, run_route);
}

#[tokio::test]
async fn dream_status_renders_the_named_run_and_missing_run() {
    let daemon = MockDaemon::start(TOKEN).await;
    let run_route = format!("{DREAM}/{RUN}");
    let missing_route = format!("{DREAM}/{MISSING}");
    daemon.enqueue(
        "GET",
        &run_route,
        200,
        json!({"success": true, "run": {"id": RUN, "status": "completed", "summary": {}}}),
    );
    daemon.enqueue(
        "GET",
        &missing_route,
        404,
        json!({"detail": format!("Dream run not found: {MISSING}")}),
    );

    replay(
        &daemon,
        "cli_v4_memory_dream_status_unsupported_prompt_syntax",
    )
    .await;
    replay(&daemon, "cli_v4_memory_dream_status_unknown_run").await;

    let requests = daemon.requests();
    let [found, missing] = requests.as_slice() else {
        panic!("expected two status requests: {requests:?}");
    };
    assert_eq!(found.method, "GET");
    assert_eq!(found.target, run_route);
    assert_eq!(missing.method, "GET");
    assert_eq!(missing.target, missing_route);
}

#[tokio::test]
async fn dream_revert_posts_to_the_named_run_and_reports_missing_run() {
    let daemon = MockDaemon::start(TOKEN).await;
    let run_route = format!("{DREAM}/{RUN}/revert");
    let missing_route = format!("{DREAM}/{MISSING}/revert");
    daemon.enqueue(
        "POST",
        &run_route,
        200,
        json!({"success": true, "restored": 0, "deleted_created_memories": 0}),
    );
    daemon.enqueue(
        "POST",
        &missing_route,
        404,
        json!({"detail": format!("Dream run not found: {MISSING}")}),
    );

    replay(&daemon, "cli_v4_memory_dream_revert_seeded").await;
    replay(&daemon, "cli_v4_memory_dream_revert_unknown_run").await;

    let requests = daemon.requests();
    let [found, missing] = requests.as_slice() else {
        panic!("expected two revert requests: {requests:?}");
    };
    assert_eq!(found.method, "POST");
    assert_eq!(found.target, run_route);
    assert!(found.body.is_none());
    assert_eq!(missing.method, "POST");
    assert_eq!(missing.target, missing_route);
}
