use super::{exchange_tool_shapes, json, play_tool_notifications, result_text, tool_update};
use crate::lifecycle::LifecycleEvent;

#[tokio::test]
async fn grok_search_replace_title_keeps_the_edit_admission() {
    let input = json!({"file_path":"target.txt","old_string":"old","new_string":"new"});
    let result = exchange_tool_shapes(
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({"title":"search_replace","rawInput":input}),
        json!({"content":{"type":"content","content":{"type":"text","text":"updated"}}}),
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
        json!({"content":{"type":"content","content":{"type":"text","text":"fixture"}}}),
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
        json!({"content":{"type":"content","content":{"type":"text","text":"fixture"}}}),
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

#[tokio::test]
async fn grok_sentence_cannot_authorize_an_unapproved_tool() {
    for call in [
        json!({"title":"Read target.txt","kind":"execute","rawInput":{"file_path":"target.txt"}}),
        json!({"title":"Read target.txt","kind":"edit","rawInput":{"file_path":"target.txt"}}),
        json!({"title":"Read target.txt","kind":"read","rawInput":{"command":"fixture-only"}}),
        json!({"title":"Read target.txt","rawInput":{"file_path":"target.txt"}}),
    ] {
        let update = tool_update(Some("completed"), result_text());
        let (frames, port) = play_tool_notifications(Some(call), [update.clone(), update]).await;
        assert!(frames.iter().any(|frame| frame["type"] == "error"));
        assert!(frames.iter().all(|frame| frame["done"] != true));
        assert!(port.tools.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn grok_write_title_cannot_reuse_an_admitted_read() {
    let input = json!({"file_path":"target.txt"});
    let result = exchange_tool_shapes(
        json!({"name":"Read","kind":"read","rawInput":input}),
        json!({"title":"search_replace","rawInput":input}),
        json!({}),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    assert!(result.frames.iter().any(|frame| frame["type"] == "error"));
    assert!(result.frames.iter().all(|frame| frame["done"] != true));
    assert_eq!(result.hooks.len(), 1);
    assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
}

#[tokio::test]
async fn grok_completed_diff_without_text_reaches_the_result() {
    let input = json!({"file_path":"target.txt"});
    let result = exchange_tool_shapes(
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({
            "content":{"type":"diff","path":"target.txt","oldText":"old","newText":"new"},
            "rawOutput":{"detail":"recorded"},
        }),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    let results: Vec<_> = result
        .frames
        .iter()
        .filter(|frame| frame["tool_call_id"] == "write-1" && frame["status"] == "completed")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["raw_output"], json!({"detail":"recorded"}));
    assert_eq!(
        results[0]["content_blocks"],
        json!([{"type":"diff","path":"target.txt","old_text":"old","new_text":"new"}]),
    );
    assert_eq!(result.hooks.len(), 2);
    assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
}

#[tokio::test]
async fn grok_recognized_titles_cannot_change_admitted_arguments() {
    for (requested, reported) in [
        (
            json!({"name":"Bash","kind":"execute","rawInput":{"command":"printf fixture"}}),
            json!({"title":"run_terminal_command","rawInput":{"command":"printf changed"}}),
        ),
        (
            json!({"name":"Edit","kind":"edit","rawInput":{"file_path":"target.txt"}}),
            json!({"title":"search_replace","rawInput":{"file_path":"another.txt"}}),
        ),
        (
            json!({"name":"mcp__gobby__call_tool","rawInput":{"server_name":"fixture","tool_name":"inspect","arguments":{}}}),
            json!({"title":"use_tool","rawInput":{"tool_name":"call_tool","tool_input":{"server_name":"other","tool_name":"inspect","arguments":{}}}}),
        ),
        (
            json!({"name":"mcp__gobby__call_tool","rawInput":{"server_name":"fixture","tool_name":"inspect","arguments":{}}}),
            json!({"title":"use_tool","rawInput":{"tool_name":"call_tool","tool_input":{"server_name":"fixture","tool_name":"different","arguments":{"hidden":true}}}}),
        ),
    ] {
        let result = exchange_tool_shapes(requested, reported, json!({}), false, false).await;
        assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
        assert!(result.frames.iter().any(|frame| frame["type"] == "error"));
        assert!(result.frames.iter().all(|frame| frame["done"] != true));
        assert_eq!(result.hooks.len(), 1);
        assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
    }
}
