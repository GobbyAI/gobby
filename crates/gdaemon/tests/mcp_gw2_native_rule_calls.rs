//! Calls a hook's rules make to an external MCP server the gateway's own backend serves.

use super::*;
use crate::common::gw2_harness::RECORDING_SERVER;

/// The daemon's first call of the server comes from a rule, so its backend connects it cold.
/// `inject_result` runs the call inline, inside the rule pass; without it the hook queues the
/// call and runs it after the pass.
#[test]
fn a_rules_call_of_an_external_server_runs_on_the_gateways_backend() {
    for (label, inline) in [("inline", true), ("queued", false)] {
        let harness = GatewayHarness::start_with_native_tools(
            HarnessOptions {
                configure: Some(Box::new(seed_recording_server)),
                backend_script: Some(POLICY_PROBE_BOOTSTRAP),
                native_mount: true,
                connect_fixture: false,
            },
            &[NATIVE_EXTERNAL_FIXTURE],
        );
        let checkout = tempfile::tempdir().expect("fixture checkout");
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let payload = format!("{label} rule call");
        create_rule(
            &harness,
            "fixture-external-rule-call",
            json!({
                "event": "before_tool",
                "when": "event.data.get('tool_name') == 'Bash'",
                "effects": [{
                    "type": "mcp_call",
                    "server": RECORDING_SERVER,
                    "tool": RECORDING_TOOL,
                    "arguments": {"payload": payload},
                    "inject_result": inline,
                    "block_on_failure": true,
                }],
            }),
        );
        let body = crate::hooks_ingress::delivery(
            "codex",
            "PreToolUse",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": format!("external-{}", agent.session_id),
                "cwd": checkout.path(),
                "machine_id": SEED_MACHINE_ID,
                "turn_id": "fixture-external-turn",
                "tool_name": "Bash",
                "tool_input": {"command": "echo fixture"},
                "tool_use_id": format!("fixture-{label}"),
            }),
        );
        let handled = harness.recorded_calls().len();
        let before = mark(&harness);
        let (status, reply) = post(
            &harness,
            "/api/hooks/execute",
            &[
                (
                    "x-gobby-envelope-id",
                    format!("n-1767225600000-fixture-{label}"),
                ),
                ("x-gobby-break-glass", harness.break_glass()),
            ],
            &body,
        );
        assert_eq!(status, 200, "{label}: {reply}");
        assert_ne!(
            reply["decision"], "block",
            "{label}: the call succeeded: {reply}"
        );
        assert_eq!(
            harness.recorded_calls()[handled..],
            [json!({"payload": payload})],
            "{label}: the server received the rule's call once"
        );
        for event in ["call_request", "dispatch"] {
            assert_eq!(
                events(&harness, &before, event).len(),
                0,
                "{label}: Python saw no {event}"
            );
        }
        harness.teardown();
    }
}

/// The rule runs while an operator's own call is decided, so its external call runs under that
/// operator, for the session and project the call names.
#[test]
fn a_rules_external_call_in_an_operators_pass_runs_on_the_gateways_backend() {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_recording_server(context)?;
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[NATIVE_EXTERNAL_FIXTURE, &format!("{TASKS}:{GET_TASK}")],
    );
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let payload = "operator rule call";
    create_rule(
        &harness,
        "fixture-external-operator-rule-call",
        json!({
            "event": "before_tool",
            "when": format!("tool_input.get('task_id') == '{TASK_REF}'"),
            "effects": [{
                "type": "mcp_call",
                "server": RECORDING_SERVER,
                "tool": RECORDING_TOOL,
                "arguments": {"payload": payload},
                "inject_result": true,
                "block_on_failure": true,
            }],
        }),
    );
    let mut body = call_body(TASKS, GET_TASK, TASK_REF);
    body["session_id"] = json!(agent.session_id);
    body["project_id"] = json!(SEED_PROJECT_ID);
    let handled = harness.recorded_calls().len();
    let before = mark(&harness);
    assert_read(&post(
        &harness,
        CALL_PATH,
        &operator_headers(&harness),
        &body,
    ));
    assert_eq!(
        harness.recorded_calls()[handled..],
        [json!({"payload": payload})],
        "the server received the rule's call once"
    );
    for event in ["call_request", "dispatch"] {
        assert_eq!(
            events(&harness, &before, event).len(),
            0,
            "Python saw no {event}"
        );
    }
}
