use serde_json::json;

use super::*;

fn tool_call(id: &str, name: &str) -> ToolCallEvent {
    ToolCallEvent {
        tool_call_id: id.into(),
        tool_name: name.into(),
        server_name: "fixture".into(),
        arguments: Default::default(),
        status: None,
        tool_kind: None,
        locations: None,
        content_blocks: None,
        raw_output: None,
    }
}

#[test]
fn classifies_case_insensitive_tool_aliases_in_tool_only_segments() {
    let aliases = [
        ("BASH", "bash"),
        ("sh", "bash"),
        ("terminal", "bash"),
        ("shell", "bash"),
        ("run_command", "bash"),
        ("exec_command", "bash"),
        ("Read", "read"),
        ("read_file", "read"),
        ("cat", "read"),
        ("Edit", "edit"),
        ("write", "edit"),
        ("multiedit", "edit"),
        ("patch", "edit"),
        ("sed", "edit"),
        ("Grep", "grep"),
        ("rg", "grep"),
        ("search", "grep"),
        ("Glob", "glob"),
        ("ls", "glob"),
        ("list_files", "glob"),
        ("find", "glob"),
        ("MCP__fixture__action", "mcp"),
        ("something_else", "unknown"),
    ];
    let mut blocks = AssistantBlocks::default();
    for (alias, _) in aliases {
        blocks.append_tool_call(&tool_call(alias, alias));
    }
    let categories: Vec<_> = blocks
        .blocks()
        .iter()
        .map(|block| {
            assert_eq!(block["type"], "tool_chain");
            assert_eq!(block["tool_calls"].as_array().expect("tool calls").len(), 1);
            block["tool_calls"][0]["tool_type"]
                .as_str()
                .expect("tool category")
        })
        .collect();
    assert_eq!(categories, aliases.map(|(_, category)| category));
    assert_eq!(blocks.visible_text(), "");
}

#[test]
fn merges_only_adjacent_text_and_thinking_and_ignores_invalid_blocks() {
    let mut blocks = AssistantBlocks::default();
    blocks.append_text("");
    blocks.append_thinking("first");
    blocks.append_thinking("");
    blocks.append_thinking(" thought");
    assert_eq!(
        blocks.blocks(),
        &[json!({"type": "thinking", "content": "first thought"})]
    );
    assert_eq!(blocks.visible_text(), "");
    blocks.append_text("first");
    blocks.append_blocks(&[
        json!(9),
        json!({"type": "text", "content": false}),
        json!({"type": "text", "content": " text"}),
        json!({"type": "attachment", "id": "fixture"}),
    ]);
    blocks.append_thinking("second thought");
    blocks.append_text("last text");
    assert_eq!(
        blocks.blocks(),
        &[
            json!({"type": "thinking", "content": "first thought"}),
            json!({"type": "text", "content": "first text"}),
            json!({"type": "attachment", "id": "fixture"}),
            json!({"type": "thinking", "content": "second thought"}),
            json!({"type": "text", "content": "last text"}),
        ]
    );
    assert_eq!(blocks.visible_text(), "first textlast text");
}

#[test]
fn provider_call_status_cannot_create_an_approval_block() {
    let mut blocks = AssistantBlocks::default();
    let mut call = tool_call("id", "Read");
    call.status = Some("pending_approval".into());
    blocks.append_tool_call(&call);
    assert_eq!(blocks.blocks()[0]["tool_calls"][0]["status"], "calling");
}

#[test]
fn updates_one_tool_in_place_and_preserves_arguments_and_falsy_output() {
    let mut blocks = AssistantBlocks::default();
    let mut call = tool_call("id", "Read");
    call.arguments.insert("file".into(), json!("fixture.txt"));
    call.tool_kind = Some("read".into());
    call.content_blocks = Some(vec![json!({"type": "text", "content": "initial"})]);
    call.raw_output = Some(json!(false));
    blocks.append_tool_call(&call);

    let mut update = tool_call("id", "Read");
    update.status = Some("in_progress".into());
    update.content_blocks = Some(vec![json!({"type": "text", "content": "update"})]);
    update.raw_output = Some(Value::Null);
    blocks.append_tool_call(&update);
    assert_eq!(blocks.blocks().len(), 1);
    let current = &blocks.blocks()[0]["tool_calls"][0];
    assert_eq!(current["arguments"], json!({"file": "fixture.txt"}));
    assert_eq!(current["raw_output"], false);
    assert_eq!(current["status"], "in_progress");

    blocks.complete_tool_call(&ToolResultEvent {
        tool_call_id: "id".into(),
        success: true,
        result: Some(json!(false)),
        error: None,
        locations: Some(vec![json!({"path": "fixture.txt"})]),
        content_blocks: Some(vec![json!({"type": "text", "content": "result"})]),
        raw_output: Some(json!(0)),
    });
    assert_eq!(blocks.blocks().len(), 1);
    let terminal = &blocks.blocks()[0]["tool_calls"][0];
    assert_eq!(
        terminal,
        &json!({
            "id": "id", "tool_name": "Read", "server_name": "fixture", "tool_type": "read",
            "status": "completed", "arguments": {"file": "fixture.txt"}, "tool_kind": "read",
            "result": false, "raw_output": 0, "locations": [{"path": "fixture.txt"}],
            "content_blocks": [
                {"type": "text", "content": "initial"},
                {"type": "text", "content": "update"},
                {"type": "text", "content": "result"},
            ],
        })
    );
}
