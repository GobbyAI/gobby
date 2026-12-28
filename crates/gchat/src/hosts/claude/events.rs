//! Translation of one turn's Claude messages into shared turn events.
use gobby_core::acp::claude::ClaudeEvent;
use serde_json::Value;

use crate::turn_output::{ToolCallEvent, ToolResultEvent, TurnEvent, TurnStreamError};
use crate::ws_turn::{TurnChunk, TurnUsage};

/// What one turn has seen so far.
#[derive(Default)]
pub(super) struct Translator {
    spoke: bool,
    /// Since the last text: a tool use, and a tool result.
    tool_used: bool,
    tool_answered: bool,
    /// The latest assistant message reported an error.
    failed: bool,
    tool_calls_count: u64,
    /// Input usage of the latest request, which is the current context load.
    request_usage: Option<Value>,
}

/// The turn's outcome, without the parts only the host knows.
pub(super) struct Finished {
    /// The Result's own text, only when the turn had none.
    pub text: Option<String>,
    pub session_id: Option<String>,
    pub tool_calls_count: u64,
    pub usage: Option<TurnUsage>,
    pub duration_ms: Option<u64>,
}

impl Translator {
    pub fn translate(&mut self, event: &ClaudeEvent) -> Vec<TurnEvent> {
        match event {
            // A subagent's messages belong to the tool call that started it.
            ClaudeEvent::Partial(message)
            | ClaudeEvent::Assistant(message)
            | ClaudeEvent::User(message)
                if !message["parent_tool_use_id"].is_null() =>
            {
                Vec::new()
            }
            ClaudeEvent::Partial(message) => {
                let event = &message["event"];
                let usage = &event["message"]["usage"];
                if event["type"] == "message_start" && usage.is_object() {
                    self.request_usage = Some(usage.clone());
                }
                Vec::new()
            }
            ClaudeEvent::Assistant(message) => {
                self.failed = !message["error"].is_null();
                if self.failed {
                    return Vec::new();
                }
                blocks(message)
                    .filter_map(|block| self.assistant_block(block))
                    .collect()
            }
            ClaudeEvent::User(message) => blocks(message)
                .filter(|block| block["type"] == "tool_result")
                .map(|block| self.tool_result(block))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn assistant_block(&mut self, block: &Value) -> Option<TurnEvent> {
        match block["type"].as_str()? {
            "thinking" => Some(TurnEvent::Thinking(string(&block["thinking"]))),
            "text" => {
                let mut text = string(&block["text"]);
                if self.tool_used || self.tool_answered {
                    text = text.trim_start_matches('\n').to_owned();
                    if text.is_empty() {
                        // The paragraph starts with the first text that shows something.
                        return None;
                    }
                    // The shared output separates text from a tool result. A denied tool
                    // can have none, so only that gap is filled here.
                    if !self.tool_answered {
                        text.insert_str(0, "\n\n");
                    }
                }
                self.spoke = true;
                self.tool_used = false;
                self.tool_answered = false;
                Some(TurnEvent::Text(TurnChunk {
                    content: text,
                    content_blocks: Vec::new(),
                }))
            }
            "tool_use" => {
                self.tool_calls_count += 1;
                self.tool_used = true;
                let tool_name = string(&block["name"]);
                Some(TurnEvent::ToolCall(ToolCallEvent {
                    tool_call_id: string(&block["id"]),
                    server_name: server_name(&tool_name).to_owned(),
                    tool_name,
                    arguments: block["input"].as_object().cloned().unwrap_or_default(),
                    status: None,
                    tool_kind: None,
                    locations: None,
                    content_blocks: None,
                    raw_output: None,
                }))
            }
            _ => None,
        }
    }

    fn tool_result(&mut self, block: &Value) -> TurnEvent {
        self.tool_answered = true;
        let text = result_text(&block["content"]);
        let success = block["is_error"] != true;
        let (result, error) = if success {
            (Some(Value::String(text)), None)
        } else {
            (None, Some(text))
        };
        TurnEvent::ToolResult(ToolResultEvent {
            tool_call_id: string(&block["tool_use_id"]),
            success,
            result,
            error,
            locations: None,
            content_blocks: None,
            raw_output: None,
        })
    }

    /// A failed Result is a typed error; the provider's text goes nowhere.
    pub fn finish(self, result: &Value) -> Result<Finished, TurnStreamError> {
        // The CLI can name an error in the subtype alone, as for a turn limit.
        let named = result["subtype"]
            .as_str()
            .is_some_and(|subtype| subtype.starts_with("error"));
        if self.failed || named || result["is_error"] == true {
            let status = result["api_error_status"]
                .as_u64()
                .and_then(|status| status.try_into().ok());
            return Err(TurnStreamError::classify(status, false, false));
        }
        let reported = &result["usage"];
        let usage = reported.is_object().then(|| {
            let input = self.request_usage.as_ref().unwrap_or(reported);
            let count = |usage: &Value, field| usage[field].as_u64().unwrap_or(0);
            let uncached = count(input, "input_tokens");
            let cache_read = count(input, "cache_read_input_tokens");
            let cache_creation = count(input, "cache_creation_input_tokens");
            TurnUsage {
                cache_creation_input_tokens: Some(cache_creation),
                cache_read_input_tokens: Some(cache_read),
                input_tokens: Some(uncached),
                output_tokens: Some(count(reported, "output_tokens")),
                total_input_tokens: Some(
                    uncached
                        .saturating_add(cache_read)
                        .saturating_add(cache_creation),
                ),
            }
        });
        Ok(Finished {
            text: result["result"]
                .as_str()
                .filter(|text| !self.spoke && !text.is_empty())
                .map(Into::into),
            session_id: result["session_id"].as_str().map(Into::into),
            tool_calls_count: self.tool_calls_count,
            usage,
            duration_ms: result["duration_ms"].as_u64(),
        })
    }
}

fn blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn server_name(tool: &str) -> &str {
    tool.strip_prefix("mcp__")
        .map_or("builtin", |rest| rest.split("__").next().unwrap_or(rest))
}

/// An item without text is named by its type, so it does not vanish.
fn result_text(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item["text"].as_str() {
                Some(text) => text.to_owned(),
                None => format!("[{}]", item["type"].as_str().unwrap_or("unknown")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn view(event: TurnEvent) -> Value {
        match event {
            TurnEvent::Text(chunk) => json!({"text": chunk.content}),
            TurnEvent::Thinking(text) => json!({"thinking": text}),
            TurnEvent::ToolCall(call) => json!({
                "call": call.tool_call_id,
                "tool": call.tool_name,
                "server": call.server_name,
                "arguments": call.arguments,
            }),
            TurnEvent::ToolResult(result) => json!({
                "result_of": result.tool_call_id,
                "success": result.success,
                "result": result.result,
                "error": result.error,
            }),
            _ => panic!("Claude sends no other event"),
        }
    }

    fn seen(translator: &mut Translator, events: &[ClaudeEvent]) -> Vec<Value> {
        events
            .iter()
            .flat_map(|event| translator.translate(event))
            .map(view)
            .collect()
    }

    fn assistant(content: Value) -> ClaudeEvent {
        ClaudeEvent::Assistant(json!({
            "type": "assistant",
            "message": {"model": "fixture-model", "content": content},
        }))
    }

    fn text(text: &str) -> ClaudeEvent {
        assistant(json!([{"type": "text", "text": text}]))
    }

    fn tool(id: &str) -> ClaudeEvent {
        assistant(json!([{"type": "tool_use", "id": id, "name": "Read", "input": {}}]))
    }

    fn tool_result(block: Value) -> ClaudeEvent {
        ClaudeEvent::User(json!({
            "type": "user",
            "message": {"role": "user", "content": [block]},
        }))
    }

    fn message_start(usage: Value) -> ClaudeEvent {
        ClaudeEvent::Partial(json!({
            "type": "stream_event",
            "event": {"type": "message_start", "message": {"usage": usage}},
        }))
    }

    fn texts(events: &[ClaudeEvent]) -> Vec<Value> {
        seen(&mut Translator::default(), events)
            .into_iter()
            .filter_map(|event| event.get("text").cloned())
            .collect()
    }

    #[test]
    fn assistant_blocks_keep_their_order() {
        let events = seen(
            &mut Translator::default(),
            &[assistant(json!([
                {"type": "thinking", "thinking": "hm", "signature": "s"},
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a"}},
                {"type": "tool_use", "id": "t2", "name": "mcp__files__read", "input": "odd"},
            ]))],
        );
        assert_eq!(
            events,
            [
                json!({"thinking": "hm"}),
                json!({"text": "answer"}),
                json!({"call": "t1", "tool": "Read", "server": "builtin",
                       "arguments": {"file_path": "a"}}),
                json!({"call": "t2", "tool": "mcp__files__read", "server": "files",
                       "arguments": {}}),
            ]
        );
    }

    #[test]
    fn tool_results_carry_their_text_as_result_or_error() {
        let cases = [
            (json!("plain"), json!(false), json!("plain"), json!(null)),
            (
                json!([{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]),
                json!(null),
                json!("one\ntwo"),
                json!(null),
            ),
            // An item without text keeps its place, without the image data.
            (
                json!([
                    {"type": "text", "text": "one"},
                    {"type": "image", "source": {"type": "base64", "data": "aGk="}},
                ]),
                json!(false),
                json!("one\n[image]"),
                json!(null),
            ),
            (json!(null), json!(false), json!(""), json!(null)),
            (json!("broken"), json!(true), json!(null), json!("broken")),
        ];
        for (content, is_error, result, error) in cases {
            let events = seen(
                &mut Translator::default(),
                &[tool_result(json!({
                    "type": "tool_result", "tool_use_id": "t1",
                    "content": content, "is_error": is_error,
                }))],
            );
            let success = error.is_null();
            assert_eq!(
                events,
                [json!({"result_of": "t1", "success": success, "result": result, "error": error})]
            );
        }
    }

    #[test]
    fn text_after_a_tool_without_a_result_starts_a_new_paragraph_once() {
        assert_eq!(
            texts(&[text("a"), tool("t1"), text("\nb"), text("c")]),
            [json!("a"), json!("\n\nb"), json!("c")]
        );
        // Text that is only newlines shows nothing and leaves the paragraph to the next text.
        assert_eq!(
            texts(&[tool("t1"), text("\n\n"), text("b")]),
            [json!("\n\nb")]
        );
    }

    #[test]
    fn text_after_a_tool_result_is_left_to_the_shared_paragraph_rule() {
        let result =
            || tool_result(json!({"type": "tool_result", "tool_use_id": "t1", "content": "done"}));
        assert_eq!(texts(&[tool("t1"), result(), text("b")]), [json!("b")]);
        assert_eq!(
            texts(&[tool("t1"), result(), text("\n"), text("\nb")]),
            [json!("b")]
        );
        // A denied second tool must not add the same paragraph twice.
        assert_eq!(
            texts(&[tool("t1"), result(), tool("t2"), text("b")]),
            [json!("b")]
        );
    }

    fn assistant_error() -> ClaudeEvent {
        ClaudeEvent::Assistant(json!({
            "type": "assistant",
            "error": "rate_limit",
            "message": {"content": [{"type": "text", "text": "private provider text"}]},
        }))
    }

    #[test]
    fn an_assistant_error_shows_nothing_and_fails_the_turn_it_ends() {
        let mut translator = Translator::default();
        assert_eq!(
            seen(&mut translator, &[text("a"), assistant_error()]),
            [json!({"text": "a"})]
        );
        let ended = translator.finish(&json!({"is_error": false, "result": "private"}));
        assert_eq!(ended.err(), Some(TurnStreamError::Internal));

        let mut translator = Translator::default();
        assert_eq!(
            seen(&mut translator, &[assistant_error(), text("shown")]),
            [json!({"text": "shown"})]
        );
        assert!(translator.finish(&json!({"is_error": false})).is_ok());
    }

    fn usage(events: &[ClaudeEvent], result: Value) -> Option<Value> {
        let mut translator = Translator::default();
        seen(&mut translator, events);
        translator
            .finish(&result)
            .unwrap()
            .usage
            .map(|usage| serde_json::to_value(usage).unwrap())
    }

    #[test]
    fn usage_comes_from_the_last_message_start_and_output_from_the_result() {
        let starts = [
            message_start(json!({"input_tokens": 1})),
            message_start(json!({
                "input_tokens": 2, "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 400, "output_tokens": 9,
            })),
        ];
        let result = json!({"usage": {
            "input_tokens": 70, "cache_read_input_tokens": 5, "output_tokens": 8,
        }});
        assert_eq!(
            usage(&starts, result.clone()),
            Some(json!({
                "input_tokens": 2, "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 400, "total_input_tokens": 432,
                "output_tokens": 8,
            }))
        );
        assert_eq!(
            usage(&[], result),
            Some(json!({
                "input_tokens": 70, "cache_read_input_tokens": 5,
                "cache_creation_input_tokens": 0, "total_input_tokens": 75,
                "output_tokens": 8,
            }))
        );
        assert_eq!(usage(&starts, json!({})), None);
    }

    fn from_subagent(event: ClaudeEvent) -> ClaudeEvent {
        let mark = |mut message: Value| {
            message["parent_tool_use_id"] = json!("t1");
            message
        };
        match event {
            ClaudeEvent::Partial(message) => ClaudeEvent::Partial(mark(message)),
            ClaudeEvent::Assistant(message) => ClaudeEvent::Assistant(mark(message)),
            ClaudeEvent::User(message) => ClaudeEvent::User(mark(message)),
            _ => panic!("a subagent sends no other event"),
        }
    }

    #[test]
    fn a_subagents_request_leaves_the_usage_alone() {
        let starts = [
            message_start(json!({"input_tokens": 2})),
            from_subagent(message_start(json!({"input_tokens": 900}))),
        ];
        let usage = usage(&starts, json!({"usage": {"output_tokens": 8}})).unwrap();
        assert_eq!(usage["total_input_tokens"], 2);
    }

    #[test]
    fn a_subagents_messages_stay_out_of_the_main_turn() {
        let mut translator = Translator::default();
        let events = [
            tool("t1"),
            from_subagent(text("inner")),
            from_subagent(tool("t2")),
            from_subagent(tool_result(json!({
                "type": "tool_result", "tool_use_id": "t2", "content": "inner",
            }))),
            from_subagent(assistant_error()),
        ];
        let calls: Vec<_> = seen(&mut translator, &events)
            .into_iter()
            .map(|event| event["call"].clone())
            .collect();
        assert_eq!(calls, [json!("t1")]);
        // The main turn still has no text, one tool and no error.
        let finished = translator
            .finish(&json!({"is_error": false, "result": "final"}))
            .unwrap();
        assert_eq!(finished.text.as_deref(), Some("final"));
        assert_eq!(finished.tool_calls_count, 1);
    }

    #[test]
    fn a_result_reports_the_turn_and_its_text_only_without_earlier_text() {
        let result = json!({
            "is_error": false, "session_id": "s1", "duration_ms": 5, "result": "final",
        });
        let silent = Translator::default().finish(&result).unwrap();
        assert_eq!(silent.text.as_deref(), Some("final"));
        assert_eq!(silent.session_id.as_deref(), Some("s1"));
        assert_eq!(silent.duration_ms, Some(5));

        let mut translator = Translator::default();
        seen(&mut translator, &[text("final"), tool("t1"), tool("t2")]);
        let spoken = translator.finish(&result).unwrap();
        assert_eq!(spoken.text, None);
        assert_eq!(spoken.tool_calls_count, 2);
    }

    #[test]
    fn a_failed_result_is_a_typed_error() {
        let cases = [
            (json!(429), TurnStreamError::RateLimited),
            (json!(401), TurnStreamError::Auth),
            (json!(529), TurnStreamError::Internal),
            (json!(null), TurnStreamError::Internal),
        ];
        for (status, expected) in cases {
            let failed = Translator::default().finish(&json!({
                "is_error": true, "api_error_status": status, "result": "private provider text",
            }));
            assert_eq!(failed.err(), Some(expected), "status={status}");
        }
        let without_status = Translator::default().finish(&json!({"is_error": true}));
        assert_eq!(without_status.err(), Some(TurnStreamError::Internal));
    }
}
