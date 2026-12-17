use serde_json::{json, Value};

use super::run;
use crate::command::operator::{cli_golden::CliGolden, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const LIST: &str = "/api/skills";

async fn replay(case: &str, response: Option<Value>) -> (CliGolden, OperatorOutput, MockDaemon) {
    let golden = CliGolden::load(case).expect("recorded skills case");
    let (group, args) = golden.invocation.argv.split_first().expect("skills group");
    assert_eq!(group, "skills");
    assert!(golden.invocation.stdin.is_none());
    let daemon = MockDaemon::start("operator").await;
    if let Some(response) = response {
        daemon.enqueue("GET", LIST, 200, response);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(args, &client).await;
    (golden, output, daemon)
}

#[tokio::test]
async fn skills_group_help_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_help", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_unknown_command_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_unknown_subcommand", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_list_unknown_option_matches_recording_without_requests() {
    let (golden, output, daemon) = replay("cli_v4_skills_list_unknown_option", None).await;
    assert!(daemon.requests().is_empty());
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[tokio::test]
async fn skills_list_matches_recording_with_category_filter() {
    let response = json!({"skills": [{
        "name": "synthetic-orchard",
        "description": "Inspect a synthetic orchard.",
        "enabled": true,
        "metadata": {"category": "fixture"},
        "project_id": null
    }]});
    let (golden, output, daemon) = replay("cli_v4_skills_list_seeded", Some(response)).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/skills?category=fixture&limit=50");
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn skills_list_filters_nested_tags_before_limit_and_projects_json() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"skills": [
            {"name": "a", "description": "No match", "enabled": false, "metadata": {"tags": ["cli"]}},
            {"name": "b", "description": "Café", "enabled": false, "version": "1.2.3",
             "metadata": {"skillport": {"category": "ops & tools", "tags": ["cli", "shell"]}}},
            {"name": "c", "description": "Another match", "enabled": false,
             "metadata": {"skillport": {"tags": ["data"]}}}
        ]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = [
        "list",
        "-c",
        "ops & tools",
        "-t",
        "data, cli",
        "--disabled",
        "-n1",
        "--json",
    ]
    .map(str::to_owned);
    let output = run(&args, &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: concat!(
                "[\n  {\n    \"name\": \"b\",\n    \"description\": \"Caf\\u00e9\",\n",
                "    \"enabled\": false,\n    \"version\": \"1.2.3\",\n",
                "    \"category\": \"ops & tools\",\n    \"tags\": [\n      \"cli\",\n",
                "      \"shell\"\n    ]\n  }\n]\n",
            )
            .into(),
            ..OperatorOutput::default()
        },
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].target,
        "/api/skills?category=ops+%26+tools&enabled=false&limit=10000"
    );
}

#[tokio::test]
async fn skills_list_truncates_description_by_character_and_escapes_terminal_fields() {
    let daemon = MockDaemon::start("operator").await;
    let prefix = "é".repeat(59);
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"skills": [{"name": "synthetic\u{1b}[31m", "enabled": false,
            "description": format!("{prefix}\nend"),
            "metadata": {"skillport": {"category": "ops\u{202e}"}}
        }]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["list".into()], &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: format!("✗ synthetic\\u{{1b}}[31m [ops\\u{{202e}}] - {prefix}\\n\n"),
            ..OperatorOutput::default()
        },
    );
}
