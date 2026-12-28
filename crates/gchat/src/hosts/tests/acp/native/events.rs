use super::*;
use crate::ws_decisions::{ChatDecision, DecisionOutcome, PlanDecision};

const TOOL_ID: &str = "initial-tool";

async fn play_events(
    provider: &'static str,
    plan_mode: bool,
    refuse_read: bool,
    updates: impl IntoIterator<Item = Value>,
) -> (Vec<Value>, Arc<Port>) {
    let (workspace, rig, host, port) = fixture_for_provider(plan_mode, provider);
    port.refuse_read.store(refuse_read, Ordering::SeqCst);
    let method = if provider == "grok" {
        "_x.ai/session_notification"
    } else {
        "session/update"
    };
    let mut notifications = String::new();
    for update in updates {
        let frame = json!({
            "jsonrpc": "2.0", "method": method,
            "params": {"sessionId": "local-acp", "update": update}
        });
        notifications.push_str(&frame.to_string());
        notifications.push('\n');
    }
    let root = &workspace.0;
    fs::write(root.join("tool-events.jsonl"), notifications).unwrap();
    let mut frames = Vec::new();
    send_turn_for_provider(&rig, TURN, provider).await;
    fs::write(root.join("send-content"), "").unwrap();
    if plan_mode {
        rig.receive_frames(&mut frames, |frame| {
            frame["content"] == "proof from local peer"
        })
        .await
        .unwrap();
        assert!(
            frames
                .iter()
                .all(|frame| frame["type"] != "plan_pending_approval")
        );
    }
    fs::write(root.join("send-result"), "").unwrap();
    if plan_mode {
        rig.receive_frames(&mut frames, |frame| {
            frame["type"] == "plan_pending_approval"
        })
        .await
        .unwrap();
        assert!(matches!(
            rig.decide(
                &target(),
                ChatDecision::Plan {
                    tool_call_id: Some(TURN),
                    decision: PlanDecision::Approve { option_id: None },
                },
            )
            .await,
            DecisionOutcome::PlanResolved { .. }
        ));
    }
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "chat_error"
    })
    .await
    .unwrap();
    assert!(root.join("prompt.json").is_file(), "{provider}: {frames:?}");
    host.stop(&target()).await.unwrap();
    (frames, port)
}

#[tokio::test]
async fn grok_rich_events_keep_the_plan_ceiling_and_publish_the_structured_plan() {
    let updates = [
        json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"check inputs"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":[
            {"type":"text","text":"<proposed_plan>fallback</proposed_plan>"},
            {"type":"image","data":"YQ==","mimeType":"image/png"}
        ]}),
        json!({"sessionUpdate":"message","role":"assistant","content":"duplicate fallback"}),
        json!({"sessionUpdate":"session_info_update","sessionInfo":{"updatedAt":"2026-12-26T00:02:00Z"}}),
        json!({"sessionUpdate":"current_mode_update","currentModeId":"bypass"}),
        json!({"sessionUpdate":"current_mode_update","currentModeId":"unknown"}),
        json!({"sessionUpdate":"usage_update","size":200,"used":40,"cost":{"amount":0}}),
        json!({"sessionUpdate":"available_commands_update","availableCommands":[
            {"name":"inspect","description":"Inspect files","input":{"hint":"path"}}
        ]}),
        json!({"sessionUpdate":"plan","entries":[{"content":"Inspect input","status":"pending"}]}),
    ];
    let (frames, port) = play_events("grok", true, false, updates).await;
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 1);
    assert!(
        frames.iter().any(|frame| {
            frame["type"] == "chat_thinking" && frame["content"] == "check inputs"
        })
    );
    assert!(frames.iter().any(|frame| {
        frame["type"] == "chat_stream"
            && frame["content"] == "<proposed_plan>fallback</proposed_plan>"
            && frame["content_blocks"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"))
    }));
    assert!(
        frames
            .iter()
            .all(|frame| frame["content"] != "duplicate fallback")
    );
    assert!(frames.iter().any(|frame| {
        frame["type"] == "session_info" && frame["updated_at"] == "2026-12-26T00:02:00Z"
    }));
    assert!(frames.iter().any(|frame| {
        frame["type"] == "session_usage_updated" && frame["context_used_tokens"] == 40
    }));
    assert!(frames.iter().any(|frame| {
        frame["type"] == "session_available_commands"
            && frame["available_commands"][0]["input"]["hint"] == "path"
    }));
    assert!(frames.iter().any(|frame| {
        frame["type"] == "plan_pending_approval"
            && frame["plan_content"] == "- [pending] Inspect input"
    }));
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

#[tokio::test]
async fn grok_marked_assistant_text_provides_a_plan_when_no_structured_plan_arrives() {
    let update = json!({"sessionUpdate":"agent_message_chunk","content":{
        "type":"text","text":"<proposed_plan>Inspect input first</proposed_plan>"
    }});
    let (frames, _) = play_events("grok", true, false, [update]).await;
    assert!(frames.iter().any(|frame| {
        frame["type"] == "plan_pending_approval" && frame["plan_content"] == "Inspect input first"
    }));
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

fn read(status: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call", "toolCallId": TOOL_ID, "name": "Read",
        "kind": "read", "status": status, "rawInput": {"file_path": "target.txt"}
    })
}

fn result_frames(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| {
            frame["tool_call_id"] == TOOL_ID
                && matches!(frame["status"].as_str(), Some("completed" | "error"))
        })
        .collect()
}

#[tokio::test]
async fn initial_completed_read_emits_a_call_then_one_result_on_both_wires() {
    for provider in ["grok", "claude"] {
        let mut call = read("completed");
        call["content"] =
            json!([{"type": "content", "content": {"type": "text", "text": "first result"}}]);
        let (frames, port) = play_events(provider, false, false, [call]).await;
        let tools: Vec<_> = frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == TOOL_ID)
            .collect();
        assert_eq!(tools.len(), 2, "{provider}");
        assert_eq!(tools[0]["tool_name"], "Read", "{provider}");
        assert_eq!(tools[0]["status"], "calling", "{provider}");
        assert_eq!(tools[1]["status"], "completed", "{provider}");
        assert_eq!(tools[1]["content_blocks"][0]["content"], "first result");
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 2, "{provider}");
        assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
        assert_eq!(hooks[1].1["is_error"], false);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn initial_failed_read_without_text_finishes_once_on_both_wires() {
    for provider in ["grok", "claude"] {
        let (frames, port) = play_events(provider, false, false, [read("failed")]).await;
        let results = result_frames(&frames);
        assert_eq!(results.len(), 1, "{provider}");
        assert_eq!(results[0]["status"], "error", "{provider}");
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 2, "{provider}");
        assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
        assert_eq!(hooks[1].1["is_error"], true);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn terminal_initial_write_without_admission_is_refused_on_both_wires() {
    for provider in ["grok", "claude"] {
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": TOOL_ID, "name": "Edit",
            "kind": "edit", "status": "completed", "rawInput": {"file_path": "target.txt"}
        });
        let (frames, port) = play_events(provider, false, false, [call]).await;
        assert_eq!(
            chat_error_text(&frames, "INTERNAL_ERROR"),
            INTERNAL_CHAT_ERROR_TEXT,
            "{provider}"
        );
        assert!(frames.iter().all(|frame| frame["tool_call_id"] != TOOL_ID));
        assert!(port.tools.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn later_result_cannot_replace_an_initial_terminal_result_on_both_wires() {
    for provider in ["grok", "claude"] {
        let mut call = read("completed");
        call["content"] =
            json!([{"type": "content", "content": {"type": "text", "text": "first result"}}]);
        let update = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": TOOL_ID, "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "late result"}}]
        });
        let (frames, port) = play_events(provider, false, false, [call, update]).await;
        let results = result_frames(&frames);
        assert_eq!(results.len(), 1, "{provider}");
        assert_eq!(
            results[0]["content_blocks"][0]["content"], "first result",
            "{provider}"
        );
        assert_eq!(port.tools.lock().unwrap().len(), 2, "{provider}");
    }
}

#[tokio::test]
async fn suppressed_read_with_initial_terminal_status_stays_hidden_on_both_wires() {
    for provider in ["grok", "claude"] {
        let (frames, port) = play_events(provider, false, true, [read("completed")]).await;
        assert!(frames.iter().all(|frame| frame["tool_call_id"] != TOOL_ID));
        assert!(frames.iter().any(|frame| frame["done"] == true));
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 1, "{provider}");
        assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
    }
}
