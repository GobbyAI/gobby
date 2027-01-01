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
        &agent.session_id,
        &agent.project_id,
        "managed CLI gmcp call",
        |payload| gmcp_call(command, payload),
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
        &binding.session_id,
        &binding.project_id,
        "session-bound web chat gmcp call",
        |payload| gmcp_call(command(), payload),
    );
    assert_eq!(answer["success"], true, "{answer}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn codex_shared_gmcp_uses_the_front_door_and_the_registered_thread() {
    use crate::common::gw2_harness::{SEED_MACHINE_ID, stdio_call};
    use gobby_core::process_identity::table::start_time;

    const HOST_FLAG: &str = "--managed-daemon";
    const TEST: &str = "mcp_gw2_native::managed_gmcp::codex_shared_gmcp_uses_the_front_door_and_the_registered_thread";
    const GMCP_PATH: &str = "GW2_SHARED_HOST_GMCP";

    // The fixture host runs the checkout gmcp with inherited stdio. The real
    // front door resolves the local process and exchanges the thread credential.
    if std::env::args().any(|arg| arg == HOST_FLAG) {
        let binary = std::env::var_os(GMCP_PATH).expect("the fixture host has a gmcp binary");
        let status = Command::new(binary).status().expect("start checkout gmcp");
        assert!(status.success(), "fixture gmcp exited with {status}");
        return;
    }

    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let (front_door, _, home, checkout, _) = harness.replay_target();
    let host = home.join("codex");
    std::fs::copy(
        std::env::current_exe().expect("locate the test binary"),
        &host,
    )
    .expect("stage the fixture host under its test home");
    let session_id = uuid::Uuid::new_v4().to_string();
    let thread_id = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        harness.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, session_type)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, 'active', 'terminal')",
            &[&session_id, &thread_id, &SEED_MACHINE_ID, &SEED_PROJECT_ID],
        ),
        1,
    );
    let call = |payload: &str, register: bool| {
        let mut command = stdio_server(&host, &home, &checkout, &front_door);
        command
            .args(["--exact", "--quiet", "--", TEST, HOST_FLAG])
            .env(GMCP_PATH, gmcp_binary());
        let reply = stdio_call(
            command,
            json!({
                "name": "call_tool",
                "arguments": external_call_arguments(payload),
                "_meta": {"threadId": thread_id},
            }),
            Duration::from_secs(45),
            |pid| {
                if register {
                    let create_time = start_time(pid).expect("read the live fixture host's start");
                    let pid = i32::try_from(pid).expect("the fixture host PID fits in the hub row");
                    assert_eq!(
                        harness.execute(
                            "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
                             VALUES ($1::text::uuid, $2, $3, $4)",
                            &[&SEED_MACHINE_ID, &thread_id, &pid, &create_time],
                        ),
                        1,
                    );
                }
            },
        )
        .expect("shared host gmcp returned one tool reply");
        structured_answer(&reply)
    };
    let unbound = mark(&harness);
    let calls = harness.recorded_calls().len();
    let answer = call("unregistered Codex worker call", false);
    assert_eq!(
        answer["error_code"], "session_credential_unbound",
        "{answer}"
    );
    assert!(events(&harness, &unbound, "op").is_empty());
    assert_eq!(harness.recorded_calls().len(), calls);

    let answer = assert_native_call(
        &harness,
        &session_id,
        SEED_PROJECT_ID,
        "registered Codex worker call",
        |payload| call(payload, true),
    );
    assert_eq!(answer["success"], true, "{answer}");
}

fn assert_native_call(
    harness: &GatewayHarness,
    session_id: &str,
    project_id: &str,
    payload: &str,
    call: impl FnOnce(&str) -> Value,
) -> Value {
    let before = mark(harness);
    let worker_before = harness.backend_log().len();
    let upstream_before = harness.recorded_calls().len();
    let answer = call(payload);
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
        &external_call_arguments(payload),
        Duration::from_secs(45),
    )
    .expect("gmcp returned one tool reply");
    structured_answer(&reply)
}

fn external_call_arguments(payload: &str) -> Value {
    json!({
        "server_name": RECORDING_SERVER,
        "tool_name": RECORDING_TOOL,
        "arguments": {"payload": payload},
    })
}

fn structured_answer(reply: &Value) -> Value {
    let answer = &reply["result"]["structuredContent"];
    assert!(
        answer.is_object(),
        "the gmcp reply carries its answer: {reply}"
    );
    answer.clone()
}
