#![cfg(unix)]

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID, SEED_PROJECT_ID,
    seed_session,
};

/// The caller's own session, on the seed's machine and project.
const OWN_SESSION: &str = "4a000000-0000-4000-8000-0000000000a1";
/// A session reference with no row: the caller has no such session. The daemon admits one
/// installed user, so a session another user owns cannot be seeded.
const FOREIGN_SESSION: &str = "4a000000-0000-4000-8000-0000000000b2";

#[test]
fn lists_tools_from_a_seeded_stdio_server() {
    let harness = GatewayHarness::start(HarnessOptions::default());
    let (status, body) = harness.get("/api/mcp/fixture-echo/tools");

    assert_eq!(status, 200, "fixture tools request returned {body}");
    assert_eq!(body["success"], true, "fixture tool listing failed: {body}");
    let mut names: Vec<_> = body["tools"]
        .as_array()
        .expect("fixture tool list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("fixture tool name"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["echo_payload", "fail_when", "repeat_payload"]);
    harness.teardown();
}

/// A native-mount harness whose worker records every policy op and before-tool pass, with
/// the caller's own session seeded.
fn native_harness() -> GatewayHarness {
    GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_session(context, OWN_SESSION, SEED_MACHINE_ID, SEED_PROJECT_ID)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
    })
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The before ops recorded since `from`, as `(resolve, server, tool)`.
fn before_ops(log: &[Value], from: usize) -> Vec<(Value, String, String)> {
    log[from..]
        .iter()
        .filter(|record| record["event"] == "op" && record["phase"] == "before")
        .map(|record| {
            (
                record["resolve"].clone(),
                record["server_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                record["tool_name"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The before-tool passes since `from` that ran outside the op, as the endpoint's would.
fn passes_outside_the_op(log: &[Value], from: usize) -> usize {
    log[from..]
        .iter()
        .filter(|record| record["event"] == "pass" && record["in_op"] != true)
        .count()
}

#[test]
fn a_proxied_fixture_call_on_the_native_mount_runs_one_resolving_op_and_no_endpoint_pass() {
    let harness = native_harness();
    let mcp = harness.mcp_session();

    let listed = harness.mcp_tool(&mcp, "list_tools", json!({"server_name": "fixture-echo"}));
    assert!(
        text(&listed).contains("echo_payload"),
        "the fixture lists through /mcp: {listed}"
    );
    let schema = harness.mcp_tool(
        &mcp,
        "get_tool_schema",
        json!({"server_name": "fixture-echo", "tool_name": "echo_payload"}),
    );
    assert!(
        text(&schema).contains("payload"),
        "the fixture gives its schema through /mcp: {schema}"
    );

    let mark = harness.policy_log().len();
    let called = harness.mcp_tool(
        &mcp,
        "call_tool",
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "through the endpoint"},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(
        called["isError"], false,
        "the proxied call answered {called}"
    );
    assert!(
        text(&called).contains("through the endpoint"),
        "the proxied call answered {called}"
    );
    let log = harness.policy_log();
    assert_eq!(
        before_ops(&log, mark),
        [(
            Value::Bool(true),
            "fixture-echo".to_owned(),
            "echo_payload".to_owned()
        )],
        "one resolving before op for the proxied call: {log:?}"
    );
    assert_eq!(
        log[mark]["event"], "op",
        "the op runs first for the proxied call: {log:?}"
    );
    assert_eq!(
        passes_outside_the_op(&log, mark),
        0,
        "the endpoint runs no pass: {log:?}"
    );

    // A session the caller does not have is refused before any op.
    let mark = harness.policy_log().len();
    let foreign = harness.mcp_tool(
        &mcp,
        "call_tool",
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "foreign"},
            "session_id": FOREIGN_SESSION,
        }),
    );
    assert!(
        !text(&foreign).contains("foreign") || foreign["isError"] == true,
        "a session the caller lacks is refused: {foreign}"
    );
    assert!(
        before_ops(&harness.policy_log(), mark).is_empty(),
        "a session the caller lacks runs no op: {:?}",
        harness.policy_log()
    );
    harness.teardown();
}

#[test]
fn a_proxied_failure_then_success_opens_one_tool_error_and_resolves_it() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let call = |fail: bool| {
        harness.mcp_tool(
            &mcp,
            "call_tool",
            json!({
                "server_name": "fixture-echo",
                "tool_name": "fail_when",
                // The tracker keys a tool error by its path, so both calls name one target.
                "arguments": {"path": "fixture/target.txt", "fail": fail},
                "session_id": OWN_SESSION,
            }),
        )
    };
    let open_errors = || {
        let rows = harness.query(
            "SELECT COALESCE(variables->'open_tool_errors', 'null'::jsonb)::text
             FROM session_variables WHERE session_id = $1::text::uuid",
            &[&OWN_SESSION],
        );
        let records = rows.first().map_or(Value::Null, |row| {
            serde_json::from_str(&row.get::<_, String>(0)).unwrap_or(Value::Null)
        });
        match records {
            Value::Array(items) => items.len(),
            Value::Object(items) => items.len(),
            _ => 0,
        }
    };

    let failed = call(true);
    assert_eq!(
        failed["isError"], true,
        "the failing call answered {failed}"
    );
    assert_eq!(open_errors(), 1, "one open tool error after the failure");
    let ops = before_ops(&harness.policy_log(), 0);
    assert_eq!(ops.len(), 1, "the failing call ran one before op: {ops:?}");

    let succeeded = call(false);
    assert_eq!(
        succeeded["isError"], false,
        "the succeeding call answered {succeeded}"
    );
    assert_eq!(open_errors(), 0, "the success resolves the open tool error");
    harness.teardown();
}
