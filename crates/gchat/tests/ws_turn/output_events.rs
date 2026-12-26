use gobby_chat::turn_output::{
    AvailableCommand, SessionUsage, ToolCallEvent, ToolResultEvent, TurnEvent,
};
use serde_json::Map;

use super::*;

const METADATA: &str = "typed metadata";
const RESULTS: &str = "typed tool results";
const SPACING: &str = "typed result spacing";
const COMPLETION: &str = "typed provider completion";
const OUTPUT_ONLY: &str = "typed output only completion";

fn tool_call(id: &str, raw_output: Value) -> TurnEvent {
    TurnEvent::ToolCall(ToolCallEvent {
        tool_call_id: id.into(),
        tool_name: "Read".into(),
        server_name: "fixture".into(),
        arguments: Map::from_iter([("path".into(), json!("fixture.txt"))]),
        status: None,
        tool_kind: None,
        locations: None,
        content_blocks: Some(Vec::new()),
        raw_output: Some(raw_output),
    })
}

fn tool_result(id: &str, result: Value) -> TurnEvent {
    TurnEvent::ToolResult(ToolResultEvent {
        tool_call_id: id.into(),
        success: true,
        result: Some(result),
        error: None,
        locations: Some(Vec::new()),
        content_blocks: None,
        raw_output: None,
    })
}

pub(super) fn script(content: &str, provider: &str) -> Vec<TurnEvent> {
    match content {
        METADATA => vec![
            TurnEvent::Thinking("considering".into()),
            TurnEvent::Text(TurnChunk {
                content: String::new(),
                content_blocks: vec![json!({"type": "text", "content": "block only"})],
            }),
            TurnEvent::SessionInfo {
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
            TurnEvent::SessionUsage(SessionUsage {
                size: Some(10),
                used: Some(12),
                cost: None,
            }),
            TurnEvent::AvailableCommands(vec![AvailableCommand {
                name: "fixture".into(),
                description: "Fixture command".into(),
                input_hint: Some("argument".into()),
            }]),
            TurnEvent::AvailableCommands(Vec::new()),
        ],
        RESULTS => vec![
            TurnEvent::Text(TurnChunk {
                content: "before tools".into(),
                content_blocks: Vec::new(),
            }),
            tool_call("a", json!(false)),
            tool_call("b", json!(0)),
            tool_result("b", json!("second")),
            tool_result("a", json!("first")),
            tool_result("c", json!("superseded")),
            tool_result("d", json!("last orphan")),
            tool_result("c", json!("replacement")),
            TurnEvent::Text(TurnChunk {
                content: "after tools".into(),
                content_blocks: Vec::new(),
            }),
        ],
        SPACING => {
            let text = |content: &str| {
                TurnEvent::Text(TurnChunk {
                    content: content.into(),
                    content_blocks: Vec::new(),
                })
            };
            vec![
                tool_call("leading", Value::Null),
                tool_result("leading", Value::Null),
                text(""),
                tool_call("blank", Value::Null),
                tool_result("blank", Value::Null),
                text(" "),
                tool_call("first", Value::Null),
                tool_result("first", Value::Null),
                text("first visible text"),
                tool_call("blocks", Value::Null),
                tool_result("blocks", Value::Null),
                TurnEvent::Text(TurnChunk {
                    content: String::new(),
                    content_blocks: vec![json!({"type": "text", "content": "block only"})],
                }),
                text("continued"),
            ]
        }
        COMPLETION => match provider {
            "claude" | "droid" => vec![TurnEvent::Thinking("provider thinking".into())],
            "codex" | "agy" => vec![
                tool_call("completion-fixture", Value::Null),
                tool_result("completion-fixture", json!("completed")),
            ],
            "grok" => vec![TurnEvent::Text(TurnChunk {
                content: String::new(),
                content_blocks: vec![json!({"type": "text", "content": "provider block"})],
            })],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

pub(super) fn completion(content: &str, provider: &str) -> Option<TurnCompletion> {
    let (sdk, context_window, (input, output, read, creation, total)) = match (content, provider) {
        (COMPLETION, "claude") => (
            "claude-id",
            Some(100),
            (Some(0), Some(7), Some(21), Some(2), Some(23)),
        ),
        (COMPLETION, "codex") => ("codex-id", Some(200), (None, Some(8), None, None, Some(40))),
        (COMPLETION, "grok") => ("grok-id", Some(300), (None, None, None, None, None)),
        (COMPLETION, "droid") => ("droid-id", None, (Some(0), Some(9), None, None, None)),
        (COMPLETION, "agy") => (
            "agy-id",
            Some(500),
            (Some(11), Some(10), Some(5), None, Some(16)),
        ),
        (OUTPUT_ONLY, "claude") => ("", None, (None, Some(12), None, None, None)),
        _ => return None,
    };
    Some(TurnCompletion {
        sdk_session_id: sdk.into(),
        tool_calls_count: 2,
        usage: Some(TurnUsage {
            cache_creation_input_tokens: creation,
            cache_read_input_tokens: read,
            input_tokens: input,
            output_tokens: output,
            total_input_tokens: total,
        }),
        context_window,
        duration_ms: Some(123),
    })
}

async fn capture(script_name: &str) -> Vec<Value> {
    capture_provider(script_name, "claude").await
}

async fn capture_provider(script_name: &str, provider: &str) -> Vec<Value> {
    let runtime = ChatRuntime::default().with_turn_host(Arc::new(FakeHost::default()));
    let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
    let mut request = turn("typed-events", script_name);
    request["provider"] = json!(provider);
    dispatch(&runtime, &connection, request).await;
    output.wait_for_done().await;
    let frames = output.take();
    assert_eq!(
        frames.iter().filter(|frame| frame["done"] == true).count(),
        1
    );
    assert_eq!(frames.last().unwrap()["done"], true);
    frames
}

#[tokio::test]
async fn typed_output_frames_preserve_scope_and_structured_text() {
    let frames = capture(METADATA).await;
    let selected: Vec<_> = frames
        .iter()
        .filter(|frame| {
            matches!(
                frame["type"].as_str(),
                Some("chat_thinking" | "session_usage_updated" | "session_available_commands")
            ) || frame.get("updated_at").is_some() && frame["type"] == "session_info"
                || frame["type"] == "chat_stream"
                    && frame["done"] == false
                    && frame["content"] == ""
        })
        .collect();
    assert_eq!(selected.len(), 6);
    for frame in &selected {
        assert_eq!(frame["request_id"], "typed-events");
        assert_eq!(frame["conversation_id"], "shared");
        assert_eq!(frame["message_id"], MESSAGE_ID);
    }
    assert_eq!(selected[0]["type"], "chat_thinking");
    assert_eq!(selected[0]["content"], "considering");
    assert_eq!(selected[1]["type"], "chat_stream");
    assert_eq!(
        selected[1]["content_blocks"],
        json!([{"type": "text", "content": "block only"}])
    );
    assert_eq!(selected[2]["type"], "session_info");
    assert_eq!(selected[2]["db_session_id"], SESSION);
    assert_eq!(selected[2]["session_ref"], SESSION_REF);
    assert_eq!(selected[2]["updated_at"], "2026-01-01T00:00:00Z");
    assert_eq!(selected[3]["type"], "session_usage_updated");
    assert_eq!(selected[3]["session_id"], SESSION);
    assert_eq!(selected[3]["project_id"], PROJECT);
    assert_eq!(selected[3]["context_window"], 10);
    assert_eq!(selected[3]["context_used_tokens"], 12);
    assert_eq!(selected[3]["context_usage_ratio"], 1.0);
    assert_eq!(selected[4]["type"], "session_available_commands");
    assert_eq!(
        selected[4]["available_commands"],
        json!([{
            "name": "fixture", "description": "Fixture command", "input": {"hint": "argument"}
        }])
    );
    assert_eq!(selected[5]["type"], "session_available_commands");
    assert_eq!(selected[5]["available_commands"], json!([]));
}

#[tokio::test]
async fn typed_results_keep_reverse_order_and_flush_distinct_orphans_before_done() {
    let frames = capture(RESULTS).await;
    let tools: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status")
        .collect();
    let order: Vec<_> = tools
        .iter()
        .map(|frame| {
            (
                frame["tool_call_id"].as_str().unwrap(),
                frame["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            ("a", "calling"),
            ("b", "calling"),
            ("b", "completed"),
            ("a", "completed"),
            ("c", "calling"),
            ("c", "completed"),
            ("d", "calling"),
            ("d", "completed"),
        ]
    );
    for frame in &tools {
        assert_eq!(frame["request_id"], "typed-events");
        assert_eq!(frame["conversation_id"], "shared");
        assert_eq!(frame["message_id"], MESSAGE_ID);
    }
    assert_eq!(tools[0]["raw_output"], false);
    assert_eq!(tools[1]["raw_output"], 0);
    assert_eq!(tools[0].get("locations"), Some(&Value::Null));
    assert_eq!(tools[0]["content_blocks"], json!([]));
    assert_eq!(tools[2]["locations"], json!([]));
    assert_eq!(tools[2].get("content_blocks"), Some(&Value::Null));
    assert_eq!(tools[2]["result"], "second");
    assert_eq!(tools[3]["result"], "first");
    assert_eq!(tools[4]["tool_name"], "unknown");
    assert_eq!(tools[5]["result"], "replacement");
    assert_eq!(tools[6]["tool_name"], "unknown");
    assert_eq!(tools[7]["result"], "last orphan");
    let chunks: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "chat_stream" && frame["done"] == false)
        .collect();
    assert_eq!(chunks[0]["content"], "before tools");
    assert_eq!(chunks[1]["content"], "\n\nafter tools");
}

#[tokio::test]
async fn result_spacing_uses_previous_nonblank_text_and_is_consumed_once() {
    let frames = capture(SPACING).await;
    let chunks: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "chat_stream" && frame["done"] == false)
        .collect();
    let content: Vec<_> = chunks
        .iter()
        .map(|frame| frame["content"].as_str().expect("stream text"))
        .collect();
    assert_eq!(
        content,
        [
            "",
            " ",
            "first visible text",
            "\n\n",
            "continued",
            "hello from the fake claude agent"
        ]
    );
    assert_eq!(
        chunks[3]["content_blocks"],
        json!([{"type": "text", "content": "block only"}])
    );
}

#[tokio::test]
async fn provider_completions_keep_independent_context_and_sparse_usage() {
    let mut actual = Vec::new();
    let mut typed_events = Vec::new();
    for (provider, event_type) in [
        ("claude", "chat_thinking"),
        ("codex", "tool_status"),
        ("grok", "chat_stream"),
        ("droid", "chat_thinking"),
        ("agy", "tool_status"),
    ] {
        let frames = capture_provider(COMPLETION, provider).await;
        let done = frames.last().expect("completion frame");
        assert_eq!(done["tool_calls_count"], 2);
        assert_eq!(done["request_id"], "typed-events");
        assert_eq!(done["message_id"], MESSAGE_ID);
        assert_eq!(done["sdk_session_id"], format!("{provider}-id"));
        let first_output = frames.iter().find(|frame| frame["type"] == event_type);
        typed_events.push(first_output.is_some_and(|frame| {
            frame["request_id"] == "typed-events"
                && frame["message_id"] == MESSAGE_ID
                && (provider != "grok" || frame["content_blocks"][0]["content"] == "provider block")
        }));
        actual.push((
            done.get("context_window").cloned(),
            done.get("usage").cloned(),
        ));
    }
    assert_eq!(
        actual,
        [
            (
                Some(json!(100)),
                Some(
                    json!({"input_tokens": 0, "output_tokens": 7, "cache_read_input_tokens": 21, "cache_creation_input_tokens": 2, "total_input_tokens": 23})
                )
            ),
            (
                Some(json!(200)),
                Some(
                    json!({"input_tokens": null, "output_tokens": 8, "cache_read_input_tokens": null, "cache_creation_input_tokens": null, "total_input_tokens": 40})
                )
            ),
            (Some(json!(300)), None),
            (
                None,
                Some(
                    json!({"input_tokens": 0, "output_tokens": 9, "cache_read_input_tokens": null, "cache_creation_input_tokens": null, "total_input_tokens": null})
                )
            ),
            (
                Some(json!(500)),
                Some(
                    json!({"input_tokens": 11, "output_tokens": 10, "cache_read_input_tokens": 5, "cache_creation_input_tokens": null, "total_input_tokens": 16})
                )
            ),
        ]
    );
    assert_eq!(typed_events, [true; 5]);
}

#[tokio::test]
async fn output_only_completion_does_not_emit_usage() {
    let frames = capture(OUTPUT_ONLY).await;
    let done = frames.last().expect("completion frame");
    assert!(done.get("usage").is_none());
    assert!(done.get("sdk_session_id").is_none());
    assert!(done.get("context_window").is_none());
}
