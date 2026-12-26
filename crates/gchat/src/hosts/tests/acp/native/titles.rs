use super::{exchange_tool_shapes, json, play_tool_notifications, result_text, tool_update};
use crate::lifecycle::LifecycleEvent;

#[tokio::test]
async fn grok_search_replace_title_keeps_the_edit_admission() {
    let input = json!({"file_path":"target.txt","old_string":"old","new_string":"new"});
    let result = exchange_tool_shapes(
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({"title":"search_replace","rawInput":input}),
        json!({"type":"content","content":{"type":"text","text":"updated"}}),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    assert!(result.effect);
    assert!(result.frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(result.hooks.len(), 2);
    assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(result.hooks[1].1["tool_name"], "Edit");
    assert_eq!(result.hooks[1].1["tool_input"], input);
}

#[tokio::test]
async fn grok_terminal_title_keeps_the_scoped_bash_admission() {
    let input = json!({"command":"printf fixture"});
    let result = exchange_tool_shapes(
        json!({"name":"Bash","kind":"execute","rawInput":input}),
        json!({"title":"run_terminal_command","rawInput":input}),
        json!({"type":"content","content":{"type":"text","text":"fixture"}}),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    assert!(result.effect);
    assert!(result.frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(result.hooks.len(), 2);
    assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(result.hooks[1].1["tool_name"], "Bash");
    assert_eq!(result.hooks[1].1["tool_input"], input);
}

#[tokio::test]
async fn grok_use_tool_title_keeps_the_nested_proxy_admission() {
    let input = json!({"server_name":"test-server","tool_name":"inspect","arguments":{}});
    let result = exchange_tool_shapes(
        json!({"name":"mcp__gobby__call_tool","kind":"other","rawInput":input}),
        json!({"title":"use_tool","rawInput":{"tool_name":"call_tool","tool_input":input}}),
        json!({"type":"content","content":{"type":"text","text":"fixture"}}),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    assert!(result.effect);
    assert!(result.frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(result.hooks.len(), 2);
    assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(result.hooks[1].1["tool_name"], "mcp__gobby__call_tool");
    assert_eq!(result.hooks[1].1["tool_input"], input);
}

#[tokio::test]
async fn grok_descriptive_read_title_preserves_the_turn() {
    let input = json!({"file_path":"target.txt"});
    for call in [
        json!({"title":"Read target.txt","name":"Read","kind":"read","rawInput":input}),
        json!({"title":"Read target.txt","kind":"read","rawInput":input}),
    ] {
        let update = tool_update(Some("completed"), result_text());
        let (frames, port) = play_tool_notifications(Some(call), [update.clone(), update]).await;
        assert!(frames.iter().any(|frame| frame["done"] == true));
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
        assert_eq!(hooks[1].1["tool_name"], "Read");
        assert_eq!(hooks[1].1["tool_input"], input);
    }
}
