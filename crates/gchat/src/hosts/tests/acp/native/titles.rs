use std::sync::Arc;

use super::{
    INTERNAL_CHAT_ERROR_TEXT, Port, assert_internal_chat_error, chat_error_text,
    exchange_tool_shapes, json, play_tool_notifications, play_tool_notifications_with_read_policy,
    result_text, tool_update,
};
use crate::lifecycle::LifecycleEvent;
use serde_json::Value;

#[tokio::test]
async fn descriptive_titles_preserve_admitted_edits_and_commands() {
    for (name, kind, title, input) in [
        (
            "Edit",
            "edit",
            "Edit target.txt",
            json!({"file_path":"target.txt"}),
        ),
        (
            "Bash",
            "execute",
            "Run the fixture command",
            json!({"command":"printf fixture"}),
        ),
    ] {
        let result = exchange_tool_shapes(
            json!({"name":name,"kind":kind,"rawInput":input}),
            json!({"title":title,"kind":kind,"rawInput":input}),
            json!({"title":title}),
            false,
            false,
        )
        .await;
        assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
        assert!(result.frames.iter().any(|frame| frame["done"] == true));
        assert_eq!(result.hooks.len(), 2, "{name}");
        assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
    }
}

#[tokio::test]
async fn descriptive_titles_cannot_hide_conflicting_kind_or_arguments() {
    for report in [
        json!({"title":"Edit target.txt","kind":"execute"}),
        json!({"title":"Edit target.txt","rawInput":{"file_path":"different.txt"}}),
        json!({"title":"Edit target.txt","rawInput":"opaque input"}),
        json!({"title":"Bash"}),
    ] {
        let input = json!({"file_path":"target.txt"});
        let result = exchange_tool_shapes(
            json!({"name":"Edit","kind":"edit","rawInput":input}),
            json!({"name":"Edit","kind":"edit","rawInput":input}),
            report,
            false,
            false,
        )
        .await;
        assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
        assert_internal_chat_error(&result.frames);
        assert_eq!(result.hooks.len(), 1);
    }
}

#[tokio::test]
async fn terminal_text_does_not_hide_conflicting_grok_arguments() {
    let input = json!({"file_path":"target.txt"});
    let result = exchange_tool_shapes(
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({"name":"Edit","kind":"edit","rawInput":input}),
        json!({
            "title":"Edit target.txt", "rawInput":{"file_path":"elsewhere.txt"},
            "content":[{"type":"content","content":{"type":"text","text":"result"}}]
        }),
        false,
        false,
    )
    .await;
    assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
    assert_internal_chat_error(&result.frames);
    assert_eq!(result.hooks.len(), 1);
}

#[tokio::test]
async fn descriptive_terminal_title_preserves_admitted_and_suppressed_reads() {
    for refuse in [false, true] {
        let call = json!({"name":"Read","kind":"read","rawInput":{"file_path":"target.txt"}});
        let mut update = tool_update(Some("completed"), None);
        update["title"] = "Read target.txt".into();
        let (frames, port) =
            play_tool_notifications_with_read_policy(Some(call), [update.clone(), update], refuse)
                .await;
        assert!(frames.iter().any(|frame| frame["done"] == true));
        let completed = frames
            .iter()
            .filter(|frame| frame["status"] == "completed")
            .count();
        assert_eq!(completed, usize::from(!refuse));
        assert_eq!(port.tools.lock().unwrap().len(), 1 + usize::from(!refuse));
    }
}

#[tokio::test]
async fn grok_search_replace_title_keeps_the_edit_admission() {
    let input = json!({"file_path":"target.txt","old_string":"old","new_string":"new"});
    for observed in alias_reports("search_replace", &input) {
        let result = exchange_tool_shapes(
            json!({"name":"Edit","kind":"edit","rawInput":input}),
            observed,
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
}

#[tokio::test]
async fn grok_terminal_title_keeps_the_scoped_bash_admission() {
    let input = json!({"command":"printf fixture"});
    for observed in alias_reports("run_terminal_command", &input) {
        let result = exchange_tool_shapes(
            json!({"name":"Bash","kind":"execute","rawInput":input}),
            observed,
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
}

#[tokio::test]
async fn grok_use_tool_title_keeps_the_nested_proxy_admission() {
    let input = json!({"server_name":"test-server","tool_name":"inspect","arguments":{}});
    let nested = json!({"tool_name":"call_tool","tool_input":input});
    for observed in alias_reports("use_tool", &nested) {
        let result = exchange_tool_shapes(
            json!({"name":"mcp__gobby__call_tool","kind":"other","rawInput":input}),
            observed,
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
}

fn alias_reports(alias: &str, input: &Value) -> [Value; 2] {
    [
        json!({"title":alias,"rawInput":input}),
        json!({"title":alias,"name":alias,"rawInput":input}),
    ]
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
async fn grok_unknown_reported_name_is_refused_with_read_title() {
    let (frames, port) = play_named_report(json!("fixture_unknown_tool"), "Read").await;
    assert_eq!(
        chat_error_text(&frames, "INTERNAL_ERROR"),
        INTERNAL_CHAT_ERROR_TEXT
    );
    assert_report_has_no_effect(&frames, &port);
}

#[tokio::test]
async fn grok_unknown_reported_name_is_refused_with_grep_title() {
    let (frames, port) = play_named_report(json!("fixture_unknown_tool"), "Grep").await;
    assert_eq!(
        chat_error_text(&frames, "INTERNAL_ERROR"),
        INTERNAL_CHAT_ERROR_TEXT
    );
    assert_report_has_no_effect(&frames, &port);
}

#[tokio::test]
async fn grok_malformed_reported_name_is_refused_with_read_title() {
    let (frames, port) = play_named_report(json!(7), "Read").await;
    assert_eq!(
        chat_error_text(&frames, "INTERNAL_ERROR"),
        INTERNAL_CHAT_ERROR_TEXT
    );
    assert_report_has_no_effect(&frames, &port);
}

async fn play_named_report(name: Value, title: &str) -> (Vec<Value>, Arc<Port>) {
    let call = json!({
        "name": name,
        "title": title,
        "rawInput": {"file_path": "target.txt"}
    });
    let update = tool_update(Some("completed"), result_text());
    play_tool_notifications(Some(call), [update.clone(), update]).await
}

fn assert_report_has_no_effect(frames: &[Value], port: &Port) {
    assert!(frames.iter().all(|frame| frame["done"] != true));
    assert!(frames.iter().all(|frame| frame["type"] != "tool_status"));
    assert!(port.tools.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grok_unknown_terminal_name_cannot_reuse_an_admitted_read() {
    for name in [json!(7), json!("fixture_unknown_tool")] {
        for content in [None, result_text()] {
            let call = json!({
                "name": "Read",
                "title": "Read target.txt",
                "kind": "read",
                "rawInput": {"file_path": "target.txt"}
            });
            let mut update = tool_update(Some("completed"), content);
            update["name"] = name.clone();
            update["title"] = "Read".into();
            let (frames, port) =
                play_tool_notifications(Some(call), [update.clone(), update]).await;
            assert_eq!(
                chat_error_text(&frames, "INTERNAL_ERROR"),
                INTERNAL_CHAT_ERROR_TEXT,
                "{name}"
            );
            let hooks = port.tools.lock().unwrap();
            assert_eq!(hooks.len(), 1);
            assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
        }
    }
}

#[tokio::test]
async fn grok_unknown_terminal_name_cannot_reuse_an_admitted_edit() {
    let input = json!({"file_path":"target.txt"});
    for content in [None, result_text()] {
        let mut update = json!({"name":"fixture_unknown_tool","title":"Edit"});
        if let Some(content) = content {
            update["content"] = content;
        }
        let result = exchange_tool_shapes(
            json!({"name":"Edit","kind":"edit","rawInput":input}),
            json!({"title":"Edit","kind":"edit","rawInput":input}),
            update,
            false,
            false,
        )
        .await;
        assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
        assert_internal_chat_error(&result.frames);
        assert_eq!(result.hooks.len(), 1);
        assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
    }
}

#[tokio::test]
async fn grok_unknown_terminal_name_cannot_reuse_a_suppressed_read() {
    for content in [None, result_text()] {
        let call = json!({"name":"Read","kind":"read","rawInput":{"file_path":"target.txt"}});
        let mut update = tool_update(Some("completed"), content);
        update["name"] = "fixture_unknown_tool".into();
        update["title"] = "Read".into();
        let (frames, port) =
            play_tool_notifications_with_read_policy(Some(call), [update.clone(), update], true)
                .await;
        assert_internal_chat_error(&frames);
        assert!(frames.iter().all(|frame| frame["type"] != "tool_status"));
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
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
        assert_internal_chat_error(&frames);
        assert!(frames.iter().all(|frame| frame["done"] != true));
        assert!(port.tools.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn grok_write_title_cannot_reuse_an_admitted_read() {
    let input = json!({"file_path":"target.txt"});
    for report in [
        json!({"title":"search_replace","rawInput":input}),
        json!({"title":"Read target.txt","name":"search_replace","rawInput":input}),
    ] {
        let result = exchange_tool_shapes(
            json!({"name":"Read","kind":"read","rawInput":input}),
            report,
            json!({}),
            false,
            false,
        )
        .await;
        assert_eq!(result.reply["result"]["outcome"]["optionId"], "once");
        assert_internal_chat_error(&result.frames);
        assert!(result.frames.iter().all(|frame| frame["done"] != true));
        assert_eq!(result.hooks.len(), 1);
        assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
    }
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
        assert_internal_chat_error(&result.frames);
        assert!(result.frames.iter().all(|frame| frame["done"] != true));
        assert_eq!(result.hooks.len(), 1);
        assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
    }
}
