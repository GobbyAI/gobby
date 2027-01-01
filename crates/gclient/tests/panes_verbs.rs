use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::OperatorOutput,
    operator_dispatch::{self, OperatorContext},
};
use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::{json, Value};
use std::path::Path;

const TOOLS: &str = "/api/mcp/gobby-workspaces/tools";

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

async fn assert_recorded(context: &OperatorContext, name: &str) {
    let case = CliGolden::load(&format!("cli_v3_panes_{name}")).expect("pane corpus case");
    let output = operator_dispatch::run(&case.invocation.argv, context).await;
    case.assert_output(output.exit, &output.stdout, &output.stderr);
}

async fn invoke(context: &OperatorContext, arguments: &[&str]) -> OperatorOutput {
    let args: Vec<_> = std::iter::once("panes")
        .chain(arguments.iter().copied())
        .map(str::to_owned)
        .collect();
    operator_dispatch::run(&args, context).await
}

fn enqueue(daemon: &MockDaemon, tool: &str, result: Value) {
    daemon.enqueue(
        "POST",
        &format!("{TOOLS}/{tool}"),
        200,
        json!({"success": true, "result": result}),
    );
}

#[tokio::test]
async fn help_and_usage_match_frozen_pane_cases_without_requests() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    for name in [
        "help",
        "unknown_subcommand",
        "close_unknown_option",
        "move_unknown_option",
        "read_unknown_option",
        "rename_unknown_option",
        "send_unknown_option",
        "split_unknown_option",
        "swap_unknown_option",
        "wait_unknown_option",
        "split_conflicting_directions",
    ] {
        assert_recorded(&context, name).await;
    }
    let incompatible = invoke(&context, &["send", "fixture", "enter", "--key", "--submit"]).await;
    assert_eq!(incompatible.exit, 2);
    assert!(incompatible
        .stderr
        .contains("panes send --key presses a key name; --submit applies to text"));
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn every_frozen_pane_refusal_preserves_its_tool_and_error() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let cases = [
        (
            "close_unknown",
            "close_pane",
            json!({"pane": "synthetic-pane"}),
        ),
        (
            "move_unknown",
            "move_pane",
            json!({"pane": "synthetic-pane", "tab": "synthetic-tab"}),
        ),
        (
            "read_unknown",
            "read_pane",
            json!({"pane": "synthetic-pane"}),
        ),
        (
            "rename_unknown",
            "rename_workspace_item",
            json!({"ref": "synthetic-pane", "name": "Synthetic title"}),
        ),
        (
            "send_unknown",
            "send_text",
            json!({"pane": "synthetic-pane", "text": "Synthetic input"}),
        ),
        (
            "swap_unknown",
            "swap_panes",
            json!({"pane": "synthetic-pane", "other": "synthetic-other"}),
        ),
        (
            "wait_unknown",
            "wait_for_pane_output",
            json!({"pane": "synthetic-pane", "pattern": "synthetic marker", "timeout_seconds": 1.0}),
        ),
    ];
    for (name, tool, _) in &cases {
        enqueue(
            &daemon,
            tool,
            json!({"success": false, "code": "not_found", "error": "Workspace 'synthetic-pane' not found"}),
        );
        assert_recorded(&context, name).await;
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), cases.len());
    for (request, (_, tool, arguments)) in requests.iter().zip(&cases) {
        assert_eq!(request.target, format!("{TOOLS}/{tool}"));
        assert_eq!(request.body.as_ref(), Some(arguments));
    }
}

#[tokio::test]
async fn split_above_swaps_only_the_new_pane_and_replaces_the_tab() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let pane = "6:1:2:3";
    enqueue(
        &daemon,
        "split_pane",
        json!({
            "panes": [{"id": "new-pane", "ref": 4}],
            "tabs": [{"id": "tab", "ref": 2, "title": "before"}]
        }),
    );
    enqueue(
        &daemon,
        "swap_panes",
        json!({"tab": {"id": "tab", "ref": 2, "title": "after"}}),
    );
    let output = invoke(
        &context,
        &[
            "split",
            pane,
            "--above",
            "--terminal",
            "adopted",
            "--node",
            "ignored",
            "--json",
        ],
    )
    .await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout).expect("split JSON"),
        json!({
            "panes": [{"id": "new-pane", "ref": 4}],
            "tabs": [{"id": "tab", "ref": 2, "title": "after"}]
        })
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, format!("{TOOLS}/split_pane"));
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({"pane": pane, "axis": "vertical", "terminal_id": "adopted"}))
    );
    assert_eq!(requests[1].target, format!("{TOOLS}/swap_panes"));
    assert_eq!(
        requests[1].body.as_ref(),
        Some(&json!({"pane": "new-pane", "other": pane}))
    );
}

#[tokio::test]
async fn moving_left_uses_the_moved_pane_id_for_the_follow_up_swap() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    enqueue(
        &daemon,
        "move_pane",
        json!({"panes": [{"id": "retained-id", "ref": 6}]}),
    );
    enqueue(&daemon, "swap_panes", json!({"tab": {"id": "destination"}}));
    let output = invoke(
        &context,
        &["move", "old-ref", "--tab", "new-tab", "--left", "beside"],
    )
    .await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "Moved pane 6 into tab new-tab\n");
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, format!("{TOOLS}/move_pane"));
    let expected_move = json!({
        "pane": "old-ref", "tab": "new-tab", "beside": "beside", "axis": "horizontal"
    });
    assert_eq!(requests[0].body.as_ref(), Some(&expected_move));
    assert_eq!(requests[1].target, format!("{TOOLS}/swap_panes"));
    assert_eq!(
        requests[1].body.as_ref(),
        Some(&json!({"pane": "retained-id", "other": "beside"}))
    );
}

#[tokio::test]
async fn pane_io_preserves_arguments_and_distinct_text_outcomes() {
    type IoCase = (
        &'static [&'static str],
        &'static str,
        Value,
        Value,
        &'static str,
    );

    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_fake_daemon(home.path());
    let context = context(home.path(), daemon.url());
    let cases: &[IoCase] = &[
        (
            &[
                "send",
                "p",
                "fixture",
                "--submit",
                "--idempotency-key",
                "first",
            ],
            "send_text",
            json!({"pane": "p", "text": "fixture", "submit": true, "idempotency_key": "first"}),
            json!({"idempotency_key": "first"}),
            "Write accepted (idempotency key first)\n",
        ),
        (
            &["send", "p", "enter", "--key", "--idempotency-key", "second"],
            "send_pane_keys",
            json!({"pane": "p", "keys": "enter", "literal": false, "idempotency_key": "second"}),
            json!({"idempotency_key": "second", "indeterminate": true, "detail": "uncertain"}),
            "Write indeterminate (idempotency key second): uncertain\n",
        ),
        (
            &["read", "p", "--lines", "5"],
            "read_pane",
            json!({"pane": "p", "lines": 5}),
            json!({"text": "display", "truncated": true, "dropped_bytes": 8}),
            "display\n(truncated, dropped 8 bytes)\n",
        ),
        (
            &[
                "wait",
                "p",
                "ready",
                "--timeout",
                "2",
                "--poll-interval",
                "0.5",
            ],
            "wait_for_pane_output",
            json!({"pane": "p", "pattern": "ready", "timeout_seconds": 2.0, "poll_interval_seconds": 0.5}),
            json!({"reason": "matched", "snapshot": {"text": "ready"}}),
            "Wait matched\nready\n",
        ),
        (
            &["wait", "p", "ready"],
            "wait_for_pane_output",
            json!({"pane": "p", "pattern": "ready"}),
            json!({"reason": "timeout"}),
            "Wait timeout\n",
        ),
        (
            &["wait", "p", "ready"],
            "wait_for_pane_output",
            json!({"pane": "p", "pattern": "ready"}),
            json!({"reason": "pane_lost"}),
            "Wait pane_lost\n",
        ),
    ];
    for (args, tool, _, reply, stdout) in cases {
        enqueue(&daemon, tool, reply.clone());
        let output = invoke(&context, args).await;
        assert_eq!(output.exit, 0, "{args:?}");
        assert_eq!(output.stdout.as_str(), *stdout, "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), cases.len());
    for (request, (_, tool, arguments, _, _)) in requests.iter().zip(cases) {
        assert_eq!(request.target, format!("{TOOLS}/{tool}"));
        assert_eq!(request.body.as_ref(), Some(arguments));
    }
}

#[tokio::test]
async fn remote_pane_verbs_refuse_before_any_tool_request() {
    let home = tempfile::tempdir().expect("temporary home");
    let daemon = MockDaemon::start("fixture-token").await;
    let context = context(home.path(), daemon.url());
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        "datastore_mode: remote\nhub_daemon_url: https://hub.invalid\n",
    )
    .expect("remote bootstrap fixture");
    let cases: &[&[&str]] = &[
        &["close", "p"],
        &["move", "p", "--tab", "t"],
        &["read", "p"],
        &["rename", "p", "name"],
        &["send", "p", "data"],
        &["split", "p", "--right"],
        &["swap", "p", "other"],
        &["wait", "p", "ready"],
    ];
    for args in cases {
        let output = invoke(&context, args).await;
        assert_eq!(output.exit, 1, "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            output
                .stderr
                .contains("workspace and pane verbs do not run on a node"),
            "{args:?}"
        );
    }
    assert!(daemon.requests().is_empty());
}
