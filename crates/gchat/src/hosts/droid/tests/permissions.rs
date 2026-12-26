use serde_json::{Value, json};

use super::{Fixture, PROMPT, completed, idle, notification, start_and_read_prompt};
use crate::caller_turn::CallerTurnEnd;
use crate::ws_config::ChatMode;
use crate::ws_decisions::{ChatDecision, DecisionOutcome, PlanDecision, ToolDecision};

pub(super) fn request(tools: Vec<Value>) -> Value {
    json!({
        "jsonrpc": "2.0", "type": "request", "factoryApiVersion": "1.0.0",
        "factoryProtocolVersion": "1.25.0", "method": "droid.request_permission",
        "id": "fixture-permission-1", "params": {"toolUses": tools, "options": [
            {"label":"Proceed once", "value":"proceed_once"},
            {"label":"Cancel", "value":"cancel"}
        ]}
    })
}

fn tool(id: &str, name: &str, input: Value, kind: &str) -> Value {
    json!({
        "toolUse": {"type":"tool_use", "id":id, "name":name, "input":input},
        "confirmationType": kind, "details": {"type":kind}
    })
}

pub(super) fn read(id: &str) -> Value {
    tool(id, "Read", json!({"file_path":"README.md"}), "read")
}

pub(super) fn reply(selected_option: &str) -> Value {
    json!({
        "jsonrpc":"2.0", "type":"response", "factoryApiVersion":"1.0.0",
        "factoryProtocolVersion":"1.25.0", "id":"fixture-permission-1",
        "result":{"selectedOption":selected_option}
    })
}

async fn expect_permission(mode: ChatMode, tools: Vec<Value>, selected_option: &str) -> Vec<Value> {
    permission_with_hook(mode, tools, selected_option, None).await
}

async fn permission_with_hook(
    mode: ChatMode,
    tools: Vec<Value>,
    selected_option: &str,
    hook: Option<Value>,
) -> Vec<Value> {
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        request(tools),
        reply(selected_option),
        idle(),
    );
    let fixture = Fixture::new(&script, mode);
    if let Some(response) = hook {
        fixture.answer_before_tool(response);
    }
    assert_eq!(
        fixture.turn("permission", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(
        completed(&fixture.frames(), "permission"),
        1,
        "child must see {selected_option}"
    );
    fixture.stop().await;
    fixture.gates()
}

#[tokio::test]
async fn permission_reply_refuses_tool_input_replacement() {
    let gates = permission_with_hook(
        ChatMode::Bypass,
        vec![read("read-1")],
        "cancel",
        Some(json!({"decision":"modify", "modified_input":{"file_path":"other.md"}})),
    )
    .await;
    assert_eq!(gates[0]["tool_input"]["file_path"], "README.md");
}

#[tokio::test]
async fn question_on_permission_rpc_is_cancelled_without_ending_the_turn() {
    let question = tool(
        "question-1",
        "AskUserQuestion",
        json!({"questions":[{"question":"fixture question"}]}),
        "read",
    );
    let gates = expect_permission(ChatMode::Bypass, vec![question], "cancel").await;
    assert!(gates.is_empty());
}

async fn resolve_plan(decision: PlanDecision<'_>, selected_option: &str) -> usize {
    const PLAN: &str = "## Fixture plan\n\n1. Read the local fixture.";
    let exit = tool("plan-1", "ExitSpecMode", json!({"plan":PLAN}), "write");
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        request(vec![exit]),
        reply(selected_option),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Plan);
    let turn = fixture.turn("plan", PROMPT);
    tokio::pin!(turn);
    let frame = tokio::select! {
        _ = &mut turn => panic!("plan turn finished before displaying its pending decision"),
        frame = fixture.frame_of_type("plan_pending_approval") => frame,
    };
    assert_eq!(frame["plan_content"], PLAN);
    assert_eq!(completed(&fixture.frames(), "plan"), 0);

    assert!(matches!(
        fixture
            .decide(ChatDecision::Plan {
                tool_call_id: Some("plan-1"),
                decision
            })
            .await,
        DecisionOutcome::PlanResolved { .. }
    ));
    assert_eq!(turn.await, CallerTurnEnd::Finished);
    let completions = completed(&fixture.frames(), "plan");
    fixture.stop().await;
    completions
}

#[tokio::test]
async fn plan_exit_shows_the_plan_before_releasing_approved_permission() {
    let completions = resolve_plan(PlanDecision::Approve { option_id: None }, "proceed_once").await;
    assert_eq!(completions, 1, "child must see proceed_once");
}

#[tokio::test]
async fn plan_exit_with_requested_changes_cancels_permission() {
    let completions = resolve_plan(
        PlanDecision::RequestChanges {
            feedback: Some("review the second file"),
        },
        "cancel",
    )
    .await;
    assert_eq!(completions, 1, "child must see cancel");
}

#[tokio::test]
async fn factory_mcp_name_reaches_the_same_policy_as_the_canonical_name() {
    let raw = tool("mcp-1", "gobby___list_mcp_servers", json!({}), "read");
    let gate = expect_permission(ChatMode::Bypass, vec![raw], "proceed_once").await;
    assert_eq!(gate[0]["tool_name"], "mcp__gobby__list_mcp_servers");

    let canonical = tool("mcp-2", "mcp__gobby__list_mcp_servers", json!({}), "read");
    let gate = permission_with_hook(
        ChatMode::Bypass,
        vec![canonical],
        "cancel",
        Some(json!({"decision":"block", "reason":"fixture policy refused the tool"})),
    )
    .await;
    assert_eq!(gate[0]["tool_name"], "mcp__gobby__list_mcp_servers");
}

#[tokio::test]
async fn malformed_mcp_names_are_cancelled_before_the_gate() {
    for name in ["___list_mcp_servers", "gobby___", "gobby___list___servers"] {
        let malformed = tool("mcp-1", name, json!({}), "read");
        let gates = expect_permission(ChatMode::Bypass, vec![malformed], "cancel").await;
        assert!(gates.is_empty(), "malformed name reached policy: {name}");
    }

    let valid = tool("mcp-1", "gobby___call_tool", json!({}), "read");
    let gates = expect_permission(ChatMode::Bypass, vec![valid], "proceed_once").await;
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0]["tool_name"], "mcp__gobby__call_tool");
}

#[tokio::test]
async fn complete_allowed_batch_gets_one_positive_reply() {
    let gates = expect_permission(
        ChatMode::Bypass,
        vec![read("read-1"), read("read-2")],
        "proceed_once",
    )
    .await;
    assert_eq!(gates.len(), 2);
    assert_eq!(gates[0]["tool_use_id"], "read-1");
    assert_eq!(gates[1]["tool_use_id"], "read-2");
}

#[tokio::test]
async fn allowed_read_cannot_approve_a_valid_but_refused_write_in_the_same_batch() {
    let create = tool(
        "write-1",
        "Create",
        json!({"file_path": "fixture.txt", "content": "fixture"}),
        "write",
    );
    let batch = vec![read("read-1"), create];
    expect_permission(ChatMode::Bypass, batch.clone(), "proceed_once").await;
    let gates = expect_permission(ChatMode::Plan, batch, "cancel").await;
    assert_eq!(gates.len(), 2);
    assert_eq!(gates[0]["tool_name"], "Read");
    assert_eq!(gates[1]["tool_name"], "Write");
}

#[tokio::test]
async fn allowed_first_tool_cannot_approve_a_malformed_second_tool() {
    let gates = expect_permission(
        ChatMode::Bypass,
        vec![read("read-1"), tool("read-2", "Read", json!([]), "read")],
        "cancel",
    )
    .await;
    assert!(
        gates.is_empty(),
        "validate the entire batch before gating tools"
    );
}

fn called(tool: &Value) -> Value {
    notification(json!({"type":"tool_call", "toolUse":tool["toolUse"]}))
}

async fn unannounced(tool: &Value, mode: ChatMode) -> Fixture {
    let script = format!(
        "{}stdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        called(tool),
        idle(),
    );
    let fixture = Fixture::new(&script, mode);
    assert_eq!(
        fixture.turn("unsolicited", PROMPT).await,
        CallerTurnEnd::Finished
    );
    fixture
}

#[tokio::test]
async fn unsolicited_read_is_gated_before_its_event() {
    let fixture = unannounced(&read("read-1"), ChatMode::Bypass).await;
    let frames = fixture.frames();
    assert_eq!(fixture.gates()[0]["tool_use_id"], "read-1");
    assert!(frames.iter().any(|frame| frame["tool_call_id"] == "read-1"));
    assert_eq!(completed(&frames, "unsolicited"), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn unsolicited_write_without_permission_aborts_even_in_bypass_mode() {
    let write = tool(
        "create-1",
        "Create",
        json!({"file_path":"fixture.txt"}),
        "write",
    );
    let fixture = unannounced(&write, ChatMode::Bypass).await;
    let frames = fixture.frames();
    assert!(frames.iter().any(|frame| frame["type"] == "error"));
    assert!(
        frames
            .iter()
            .all(|frame| frame["tool_call_id"] != "create-1")
    );
    assert_eq!(completed(&frames, "unsolicited"), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn matching_execution_consumes_approval_once_and_duplicate_is_ignored() {
    let read = read("read-1");
    let call = called(&read);
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nstdout {call}\nstdout {call}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        request(vec![read]),
        reply("proceed_once"),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("matched", PROMPT).await,
        CallerTurnEnd::Finished
    );
    let frames = fixture.frames();
    assert_eq!(completed(&frames, "matched"), 1);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| {
                frame["type"] == "tool_status"
                    && frame["tool_call_id"] == "read-1"
                    && frame["status"] == "calling"
            })
            .count(),
        1
    );
    assert_eq!(fixture.gates().len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn only_a_result_for_an_execution_in_this_turn_reaches_output() {
    let call = called(&read("read-1"));
    let result = |id: &str| {
        notification(json!({
            "type": "tool_result",
            "messageId": "msg-1",
            "toolUseId": id,
            "content": {"success": true},
            "isError": false
        }))
    };
    let script = format!(
        "{}stdout {call}\nstdout {}\nstdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        result("foreign-execution"),
        result("read-1"),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("results", PROMPT).await,
        CallerTurnEnd::Finished
    );

    let frames = fixture.frames();
    let results: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["status"] == "completed")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "read-1");
    assert_eq!(results[0]["result"], json!({"success": true}));
    assert_eq!(completed(&frames, "results"), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn reused_execution_id_with_changed_input_interrupts_the_turn() {
    let changed = called(&tool(
        "read-1",
        "Read",
        json!({"file_path":"different.md"}),
        "read",
    ));
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nstdout {changed}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        request(vec![read("read-1")]),
        reply("proceed_once"),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("changed", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(fixture.gates().len(), 1);
    let frames = fixture.frames();
    assert!(frames.iter().any(|frame| frame["type"] == "error"));
    assert_eq!(completed(&frames, "changed"), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn create_respects_the_stored_plan_ceiling() {
    let create = tool(
        "create-1",
        "Create",
        json!({"file_path":"fixture.txt", "content":"ok"}),
        "write",
    );
    let allowed = expect_permission(ChatMode::Bypass, vec![create.clone()], "proceed_once").await;
    let denied = expect_permission(ChatMode::Plan, vec![create], "cancel").await;
    assert_eq!(allowed[0]["tool_name"], "Write");
    assert_eq!(denied[0]["tool_name"], "Write");
}

#[tokio::test]
async fn edit_respects_the_stored_plan_ceiling() {
    let edit = tool(
        "edit-1",
        "Edit",
        json!({
            "file_path":"fixture.txt", "old_string":"before", "new_string":"after"
        }),
        "write",
    );
    let allowed = expect_permission(ChatMode::Bypass, vec![edit.clone()], "proceed_once").await;
    let denied = expect_permission(ChatMode::Plan, vec![edit], "cancel").await;
    assert_eq!(allowed[0]["tool_name"], "Edit");
    assert_eq!(denied[0]["tool_name"], "Edit");
}

async fn in_flight_mode_change(refuse_persist: bool, expected_edit_reply: &str) -> usize {
    let mut read_request = request(vec![read("read-1")]);
    read_request["id"] = json!("first-read");
    let mut read_reply = reply("proceed_once");
    read_reply["id"] = json!("first-read");
    let edit_request = request(vec![tool(
        "edit-1",
        "Edit",
        json!({"file_path":"fixture.txt", "old_string":"before", "new_string":"after"}),
        "write",
    )]);
    let script = format!(
        "{}stdout {read_request}\nexpect-stdin-json {read_reply}\nstdout {edit_request}\n\
         expect-stdin-json {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        reply(expected_edit_reply),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Plan);
    fixture.answer_before_tool(json!({"decision":"ask"}));
    let turn = fixture.turn("mode-change", PROMPT);
    tokio::pin!(turn);
    let frame = tokio::select! {
        _ = &mut turn => panic!("turn finished before its first permission was visible"),
        frame = fixture.frame_of_type("tool_status") => frame,
    };
    assert_eq!(frame["status"], "pending_approval");
    assert_eq!(frame["tool_call_id"], "read-1");
    fixture.set_mode(ChatMode::Bypass, refuse_persist).await;
    let frames = fixture.frames();
    if refuse_persist {
        assert!(frames.iter().any(|frame| frame["code"] == "FIXTURE_CONFIG"));
    } else {
        assert_eq!(fixture.configured_mode(), Some(ChatMode::Bypass));
    }
    assert_eq!(
        fixture
            .decide(ChatDecision::Tool {
                tool_call_id: "read-1",
                decision: ToolDecision::Approve
            })
            .await,
        DecisionOutcome::Quiet,
    );
    assert_eq!(turn.await, CallerTurnEnd::Finished);
    let completions = completed(&fixture.frames(), "mode-change");
    fixture.stop().await;
    completions
}

#[tokio::test]
async fn next_in_bound_edit_observes_the_settled_mode_change() {
    assert_eq!(in_flight_mode_change(false, "proceed_once").await, 1);
}

#[tokio::test]
async fn next_in_bound_edit_refuses_when_the_mode_change_is_unsettled() {
    assert_eq!(in_flight_mode_change(true, "cancel").await, 1);
}

async fn permission_batch_across_mode_change(
    change_mode: bool,
    expected_reply: &str,
) -> (Option<String>, usize) {
    const REPLY_OBSERVED: &str = "batch-permission-observed";
    let edit = tool(
        "edit-companion",
        "Edit",
        json!({"file_path":"fixture.txt", "old_string":"before", "new_string":"after"}),
        "write",
    );
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nwrite {REPLY_OBSERVED} {expected_reply}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        request(vec![read("prompted-read"), edit]),
        reply(expected_reply),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    fixture.answer_before_tool(json!({"decision":"ask"}));
    let turn = fixture.turn("permission-batch-mode", PROMPT);
    tokio::pin!(turn);
    let frame = tokio::select! {
        _ = &mut turn => panic!("batch must wait for its first decision"),
        frame = fixture.frame_of_type("tool_status") => frame,
    };
    assert_eq!(frame["status"], "pending_approval");
    assert_eq!(frame["tool_call_id"], "prompted-read");
    let gates = fixture.gates();
    assert_eq!(gates.len(), 2, "preflight must gate the whole batch");
    assert_eq!(gates[1]["tool_name"], "Edit");
    if change_mode {
        fixture.set_mode(ChatMode::Plan, false).await;
        assert_eq!(fixture.configured_mode(), Some(ChatMode::Plan));
    }
    assert_eq!(
        fixture
            .decide(ChatDecision::Tool {
                tool_call_id: "prompted-read",
                decision: ToolDecision::Approve,
            })
            .await,
        DecisionOutcome::Quiet,
    );
    assert_eq!(turn.await, CallerTurnEnd::Finished);
    let observed = std::fs::read_to_string(fixture.workspace().join(REPLY_OBSERVED)).ok();
    let completions = completed(&fixture.frames(), "permission-batch-mode");
    fixture.stop().await;
    (observed, completions)
}

#[tokio::test]
async fn batch_refuses_when_mode_tightens_during_a_prompted_tool() {
    let (observed, completions) = permission_batch_across_mode_change(true, "cancel").await;
    assert_eq!(
        observed.as_deref(),
        Some("cancel"),
        "exact fake-child wire reply"
    );
    assert_eq!(completions, 1);
}

#[tokio::test]
async fn batch_allows_after_a_prompt_when_mode_stays_unchanged() {
    let (observed, completions) = permission_batch_across_mode_change(false, "proceed_once").await;
    assert_eq!(
        observed.as_deref(),
        Some("proceed_once"),
        "exact fake-child wire reply"
    );
    assert_eq!(completions, 1);
}

#[tokio::test]
async fn synthetic_apply_patch_requires_every_target_to_be_in_bound() {
    // Synthetic input. Provider activation needs a version-pinned pre-effect capture.
    let patch = |second: &str| {
        tool(
            "patch-1",
            "ApplyPatch",
            json!({"patch": format!(
                "*** Begin Patch\n*** Add File: first.txt\n+first\n*** Add File: {second}\n+second\n*** End Patch"
            )}),
            "write",
        )
    };
    expect_permission(ChatMode::Bypass, vec![patch("second.txt")], "proceed_once").await;
    expect_permission(ChatMode::Bypass, vec![patch("../outside.txt")], "cancel").await;
    let unreadable = tool("patch-2", "ApplyPatch", json!({"patch": "opaque"}), "write");
    let gates = expect_permission(ChatMode::Bypass, vec![unreadable], "cancel").await;
    assert!(
        gates.is_empty(),
        "unreadable targets must never reach policy"
    );
}

#[tokio::test]
async fn execute_respects_the_stored_plan_ceiling() {
    let execute = tool(
        "execute-1",
        "Execute",
        json!({"command":"printf ok > fixture.txt"}),
        "execute",
    );
    let allowed = expect_permission(ChatMode::Bypass, vec![execute.clone()], "proceed_once").await;
    let denied = expect_permission(ChatMode::Plan, vec![execute], "cancel").await;
    assert_eq!(allowed[0]["tool_name"], "Bash");
    assert_eq!(denied[0]["tool_name"], "Bash");
}
