use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
use serde_json::{json, Value};
use std::path::Path;

const DEFINITIONS: &str = "/api/agents/definitions";
const DEFINITION: &str = "/api/agents/definitions/synthetic-checkout-agent";
const MISSING: &str = "/api/agents/definitions/synthetic-unknown";
const DEFINITION_ID: &str = "a3110000-0000-4000-8000-000000000002";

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
    assert_eq!(requests[0].target, DEFINITIONS);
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
