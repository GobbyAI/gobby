use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::{json, Value};
use std::path::Path;

const LIST: &str = "/api/mcp/gobby-workspaces/tools/list_nodes";
const OWNER: &str = "21000000-0000-4000-8000-000000000001";
const NODE: &str = "21000000-0000-4000-8000-000000000002";
const SEEN: &str = "2026-01-01T00:00:00+00:00";

fn context(home: &Path, url: &str) -> OperatorContext {
    let bootstrap = json!({"api_key": "fixture-token", "files_home": home});
    std::fs::write(home.join("bootstrap.yaml"), bootstrap.to_string())
        .expect("write fake bootstrap");
    OperatorContext {
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        config_path: None,
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(url.to_owned()),
    }
}

/// The client sends nothing until the PID file proves who owns the local listener.
fn claim_daemon(home: &Path) -> PidFileClaim {
    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon PID file")
        .expect("fixture daemon PID file available")
}

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v3_nodes_{name}")).expect("nodes corpus case")
}

fn node_row() -> Value {
    json!({
        "id": NODE, "hostname": "synthetic-cli-node", "os": "synthetic-os",
        "label": null, "tailscale_name": null, "owner_user_id": OWNER,
        "first_seen": SEEN, "last_seen": SEEN, "ref": 0, "local": true
    })
}

#[tokio::test]
async fn help_and_usage_match_frozen_nodes_cases_without_contacting_daemon() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    for name in ["help", "unknown_subcommand", "list_unknown_option"] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn nodes_list_matches_the_frozen_json_and_forwards_the_selector() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    let _claim = claim_daemon(home.path());
    daemon.enqueue(
        "POST",
        LIST,
        200,
        json!({"success": true, "result": {"nodes": [node_row()]}}),
    );
    let case = golden("list_json");
    let output = operator_dispatch::run(&case.invocation.argv, &context).await;
    let stdout = output
        .stdout
        .replace(NODE, "@uuid:1@")
        .replace(OWNER, "@uuid:2@")
        .replace(SEEN, "@ts:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, LIST);
    assert_eq!(requests[0].body.as_ref(), Some(&json!({"node": NODE})));
}

#[tokio::test]
async fn nodes_list_preserves_text_and_empty_roster() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    let _claim = claim_daemon(home.path());
    let mut remote = node_row();
    remote["id"] = json!("21000000-0000-4000-8000-000000000003");
    remote["ref"] = json!(6);
    remote["hostname"] = json!("synthetic-remote");
    remote["label"] = json!("Builder");
    remote["local"] = json!(false);
    daemon.enqueue(
        "POST",
        LIST,
        200,
        json!({"success": true, "result": {"nodes": [node_row(), remote]}}),
    );
    daemon.enqueue(
        "POST",
        LIST,
        200,
        json!({"success": true, "result": {"nodes": []}}),
    );
    let arguments = ["nodes".to_owned(), "list".to_owned()];
    let populated = operator_dispatch::run(&arguments, &context).await;
    assert_eq!(populated.exit, 0);
    assert_eq!(
        populated.stdout,
        "0  synthetic-cli-node  local\n6  synthetic-remote  Builder\n"
    );
    assert!(populated.stderr.is_empty());
    let empty = operator_dispatch::run(&arguments, &context).await;
    assert_eq!(empty.exit, 0);
    assert_eq!(empty.stdout, "No nodes found.\n");
    assert!(empty.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request.body == Some(json!({}))));
}

#[tokio::test]
async fn nodes_list_preserves_tool_refusal_even_in_json_mode() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    let _claim = claim_daemon(home.path());
    daemon.enqueue(
        "POST",
        LIST,
        200,
        json!({"success": true, "result": {
            "success": false, "code": "not_found", "error": "Node 'absent' not found"
        }}),
    );
    let arguments = ["nodes", "list", "--node", "absent", "--json"].map(str::to_owned);
    let output = operator_dispatch::run(&arguments, &context).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: Failed to list nodes: Node 'absent' not found (not_found)\n"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body.as_ref(), Some(&json!({"node": "absent"})));
}
