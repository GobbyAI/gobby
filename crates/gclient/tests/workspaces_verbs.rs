use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::{json, Value};
use std::path::Path;

const TOOLS: &str = "/api/mcp/gobby-workspaces/tools";
const WORKSPACE: &str = "a3110000-0000-4000-8000-000000000011";
const TAB: &str = "a3110000-0000-4000-8000-000000000012";
const MACHINE: &str = "a3110000-0000-4000-8000-000000000013";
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

fn claim_fake_daemon(home: &Path) -> PidFileClaim {
    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon PID file")
        .expect("fixture daemon PID file available")
}

fn workspace(reference: u32, name: &str) -> Value {
    json!({
        "id": WORKSPACE, "machine_id": MACHINE, "ref": reference, "name": name,
        "focused_project_id": null, "focused_tab_id": null,
        "created_at": SEEN, "updated_at": SEEN,
    })
}

async fn assert_recorded(context: &OperatorContext, name: &str) {
    let case =
        CliGolden::load(&format!("cli_v3_workspaces_{name}")).expect("workspace corpus case");
    let output = operator_dispatch::run(&case.invocation.argv, context).await;
    let stdout = output
        .stdout
        .replace(WORKSPACE, "@uuid:1@")
        .replace(TAB, "@uuid:1@")
        .replace(MACHINE, "@uuid:2@")
        .replace(SEEN, "@ts:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
}

#[tokio::test]
async fn help_and_usage_match_the_frozen_workspace_cases_without_requests() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    for name in [
        "help",
        "unknown_subcommand",
        "list_unknown_option",
        "show_unknown_option",
        "create_unknown_option",
        "delete_unknown_option",
        "rebalance_tab_unknown_option",
    ] {
        assert_recorded(&context, name).await;
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn request_and_reply_parity_covers_every_workspace_leaf() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let seeded = workspace(21, "synthetic-cli-workspace");
    let mut shown = seeded.clone();
    shown["node_ref"] = json!(0);
    let cases = [
        (
            "list_json",
            "list_workspaces",
            json!({}),
            json!({"node_ref": 0, "workspaces": [seeded.clone()]}),
        ),
        (
            "show_seeded",
            "get_workspace",
            json!({"workspace": WORKSPACE}),
            json!({"workspace": shown, "tabs": [], "panes": []}),
        ),
        (
            "create_empty",
            "create_workspace",
            json!({"name": "synthetic-workspace"}),
            json!({"workspace": workspace(0, "synthetic-workspace")}),
        ),
        (
            "delete_empty",
            "close_workspace",
            json!({"workspace": WORKSPACE}),
            json!({"workspace": seeded}),
        ),
        (
            "rebalance_tab_seeded",
            "rebalance_tab",
            json!({"tab": TAB, "columns": 120, "rows": 24}),
            json!({"tab": {"id": TAB}}),
        ),
        (
            "show_unknown",
            "get_workspace",
            json!({"workspace": "synthetic-unknown"}),
            json!({"success": false, "code": "not_found", "error": "Workspace 'synthetic-unknown' not found"}),
        ),
        (
            "delete_unknown",
            "close_workspace",
            json!({"workspace": "synthetic-unknown"}),
            json!({"success": false, "code": "not_found", "error": "Workspace 'synthetic-unknown' not found"}),
        ),
        (
            "rebalance_tab_unknown",
            "rebalance_tab",
            json!({"tab": "synthetic-tab", "columns": 80, "rows": 24}),
            json!({"success": false, "code": "not_found", "error": "Workspace 'synthetic-tab' not found"}),
        ),
    ];
    for (name, tool, _, result) in &cases {
        daemon.enqueue(
            "POST",
            &format!("{TOOLS}/{tool}"),
            200,
            json!({"success": true, "result": result}),
        );
        assert_recorded(&context, name).await;
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), cases.len());
    for (request, (_, tool, arguments, _)) in requests.iter().zip(&cases) {
        assert_eq!(request.target, format!("{TOOLS}/{tool}"));
        assert_eq!(request.body.as_ref(), Some(arguments));
    }
}

#[tokio::test]
async fn ref_with_node_component_overrides_the_node_option() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    for reference in ["21", "6:21"] {
        daemon.enqueue(
            "POST",
            &format!("{TOOLS}/get_workspace"),
            200,
            json!({"success": true, "result": {"workspace": {"ref": 21, "node_ref": 6, "name": "Demo"}}}),
        );
        let args = ["workspaces", "show", reference, "--node", "fixture-node"].map(str::to_owned);
        let output = operator_dispatch::run(&args, &context).await;
        assert_eq!(output.exit, 0, "workspace CLI stderr: {}", output.stderr);
        assert_eq!(output.stdout, "Workspace 6:21  Demo\n");
        assert!(output.stderr.is_empty());
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({"workspace": "21", "node": "fixture-node"}))
    );
    assert_eq!(
        requests[1].body.as_ref(),
        Some(&json!({"workspace": "6:21"}))
    );
}

#[tokio::test]
async fn workspace_verbs_refuse_remote_and_unreadable_bootstrap_before_requests() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        "datastore_mode: remote\nhub_daemon_url: https://hub.invalid\n",
    )
    .expect("write remote bootstrap fixture");
    assert_recorded(&context, "delete_unknown_option").await;
    let cases: &[&[&str]] = &[
        &["workspaces", "list"],
        &["workspaces", "show", "9:21"],
        &["workspaces", "create", "Demo"],
        &["workspaces", "delete", "9:21", "--node", "foreign-node"],
        &["workspaces", "rebalance-tab", "9:21:1", "--rows", "24"],
    ];
    for case in cases {
        let args: Vec<_> = case.iter().map(|arg| (*arg).to_owned()).collect();
        let output = operator_dispatch::run(&args, &context).await;
        assert_eq!(output.exit, 1, "{case:?}");
        assert!(output.stdout.is_empty(), "{case:?}");
        assert!(output.stderr.contains(
            "workspace and pane verbs do not run on a node; they would act on the hub host's panes"
        ), "{case:?}: {}", output.stderr);
    }

    let broken_home = tempfile::tempdir().expect("temporary home for unreadable bootstrap");
    std::fs::create_dir(broken_home.path().join("bootstrap.yaml"))
        .expect("directory in place of bootstrap");
    let mut broken_context = context;
    broken_context.gobby_home = broken_home.path().to_path_buf();
    let args = ["workspaces", "delete", "21"].map(str::to_owned);
    let output = operator_dispatch::run(&args, &broken_context).await;
    assert_eq!(output.exit, 3);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.contains("cannot read bootstrap"));
    assert!(daemon.requests().is_empty());
}
