use serde_json::{json, Value};

use super::{run, OperatorClient, OperatorOutput};
use crate::command::operator::cli_golden::CliGolden;
use crate::mock_daemon::MockDaemon;

const STATS: &str = "/api/memories/stats";
const PROJECT: &str = "e0ced3b4-ff4b-481d-b40a-74eed09ac926";

async fn replay(case: &str, stats: Option<Value>) -> (CliGolden, OperatorOutput, MockDaemon) {
    let golden = CliGolden::load(case).expect("recorded memory case");
    let (group, arguments) = golden.invocation.argv.split_first().expect("memory group");
    assert_eq!(group, "memory");
    assert!(golden.invocation.stdin.is_none());

    let cwd = tempfile::tempdir().expect("isolated working directory");
    if golden.invocation.cwd.as_deref() == Some("project") {
        let marker = cwd.path().join(".gobby");
        std::fs::create_dir(&marker).expect("project marker directory");
        std::fs::write(
            marker.join("project.json"),
            json!({"id": PROJECT}).to_string(),
        )
        .expect("project marker");
    }
    let daemon = MockDaemon::start("operator").await;
    if let Some(stats) = stats {
        daemon.enqueue("GET", STATS, 200, stats);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(arguments, cwd.path(), &client).await;
    (golden, output, daemon)
}

#[tokio::test]
async fn memory_help_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_help", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn unknown_memory_command_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_unknown_subcommand", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_stats_matches_recording_without_implicit_project_scope() {
    let (golden, output, daemon) = replay(
        "cli_v4_memory_stats_seeded",
        Some(json!({"total_count": 1, "by_type": {"fact": 1}})),
    )
    .await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, STATS);
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn unknown_stats_option_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_stats_unknown_option", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_stats_accepts_project_name_and_uuid_options() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "synthetic-project"}]),
    );
    let target = format!("{STATS}?project_id={PROJECT}");
    for _ in 0..2 {
        daemon.enqueue("GET", STATS, 200, json!({"total_count": 0, "by_type": {}}));
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    for (option, project) in [("--project", "synthetic-project"), ("-p", PROJECT)] {
        let arguments = ["stats", option, project].map(str::to_owned);
        let output = run(&arguments, cwd.path(), &client).await;
        assert_eq!(
            output,
            OperatorOutput {
                stdout: "Memory Statistics:\n  Total Memories: 0\n".into(),
                ..OperatorOutput::default()
            },
            "{option}",
        );
    }
    let requests = daemon.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.target.as_str())
            .collect::<Vec<_>>(),
        ["/api/projects", target.as_str(), target.as_str()],
    );
}

#[tokio::test]
async fn memory_stats_prints_the_breakdown_in_type_order() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        STATS,
        200,
        json!({"total_count": 3, "by_type": {"pattern": 2, "fact": 1}}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["stats".into()], cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout:
                "Memory Statistics:\n  Total Memories: 3\n  By Type:\n    fact: 1\n    pattern: 2\n"
                    .into(),
            ..OperatorOutput::default()
        },
    );
}
