use super::*;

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
    fs::write(root.join("send-result"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "error"
    })
    .await
    .unwrap();
    assert!(root.join("prompt.json").is_file(), "{provider}: {frames:?}");
    host.stop(&target()).await.unwrap();
    (frames, port)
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
        assert!(
            frames.iter().any(|frame| frame["type"] == "error"),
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
