use std::process::Command;
use std::time::Duration;

use gobby_core::session_credential::{self, cli_pid_key};
use serde_json::{Value, json};

use super::external_harness;
use crate::common::gw2_harness::{
    GatewayHarness, NATIVE_EXTERNAL_FIXTURE, RECORDING_SERVER, RECORDING_TOOL, SEED_PROJECT_ID,
    gmcp_binary, stdio_exchange, stdio_server,
};
use crate::mcp_gw2_agent::{CALL_PATH, events, mark};

#[test]
fn managed_cli_gmcp_uses_the_front_door_and_the_bound_run() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let (front_door, _, home, checkout, _) = harness.replay_target();
    let mut command = stdio_server(&gmcp_binary(), &home, &checkout, &front_door);
    agent.bind_stdio(&mut command);

    let answer = assert_native_call(
        &harness,
        command,
        &agent.session_id,
        &agent.project_id,
        "managed CLI gmcp call",
    );
    assert_eq!(answer["success"], true, "{answer}");
}

#[test]
fn web_chat_bound_gmcp_uses_the_bootstrap_front_door_and_chat_session() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let binding = harness.session_credential(SEED_PROJECT_ID);
    assert_eq!(
        harness.execute(
            "UPDATE sessions SET session_type = 'web_chat', source = 'claude'
             WHERE id = $1::text::uuid",
            &[&binding.session_id],
        ),
        1,
    );
    let (front_door, _, home, checkout, _) = harness.replay_target();
    let command = || {
        let mut command = stdio_server(&gmcp_binary(), &home, &checkout, &front_door);
        command
            .env_remove("GOBBY_DAEMON_URL")
            .env("GOBBY_SESSION_ID", &binding.session_id)
            .env("GOBBY_PROJECT_ID", &binding.project_id)
            .env("GOBBY_SOURCE", "claude");
        command
    };
    let unbound = mark(&harness);
    let calls = harness.recorded_calls().len();
    let answer = gmcp_call(command(), "unbound web chat gmcp call");
    assert_eq!(answer["error_code"], "session_credential_unbound");
    assert!(events(&harness, &unbound, "op").is_empty());
    assert_eq!(harness.recorded_calls().len(), calls);

    session_credential::store(&home, &[cli_pid_key(std::process::id())], &binding)
        .expect("bind the chat provider process to its existing session");
    let answer = assert_native_call(
        &harness,
        command(),
        &binding.session_id,
        &binding.project_id,
        "session-bound web chat gmcp call",
    );
    assert_eq!(answer["success"], true, "{answer}");
}

fn assert_native_call(
    harness: &GatewayHarness,
    command: Command,
    session_id: &str,
    project_id: &str,
    payload: &str,
) -> Value {
    let before = mark(harness);
    let worker_before = harness.backend_log().len();
    let upstream_before = harness.recorded_calls().len();
    let answer = gmcp_call(command, payload);
    assert_eq!(answer["result"]["content"][0]["text"], payload, "{answer}");
    assert_eq!(answer["result"]["isError"], false, "{answer}");
    let decisions = events(harness, &before, "op_reply");
    let [decision] = decisions.as_slice() else {
        panic!("expected one native before-policy decision, got {decisions:?}");
    };
    assert_eq!(decision["decision"], "allow");
    assert_eq!(decision["effective_session_id"], session_id);
    assert_eq!(decision["dispatch_project_id"], project_id);
    assert_eq!(harness.recorded_calls().len() - upstream_before, 1);
    assert!(events(harness, &before, "dispatch").is_empty());
    let tool_path = format!("/api/mcp/{RECORDING_SERVER}/tools/{RECORDING_TOOL}");
    assert!(harness.backend_log()[worker_before..].iter().all(|record| {
        let path = record["path"].as_str();
        path != Some(CALL_PATH) && path != Some(tool_path.as_str())
    }));
    answer
}

fn gmcp_call(command: Command, payload: &str) -> Value {
    let reply = stdio_exchange(
        command,
        "call_tool",
        &json!({
            "server_name": RECORDING_SERVER,
            "tool_name": RECORDING_TOOL,
            "arguments": {"payload": payload},
        }),
        Duration::from_secs(45),
    )
    .expect("gmcp returned one tool reply");
    let answer = &reply["result"]["structuredContent"];
    assert!(
        answer.is_object(),
        "the gmcp reply carries its answer: {reply}"
    );
    answer.clone()
}
