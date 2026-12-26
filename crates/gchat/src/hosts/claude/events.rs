//! Translation of one turn's Claude messages into shared turn events.
use gobby_core::acp::claude::ClaudeEvent;
use serde_json::Value;

use crate::turn_output::{TurnEvent, TurnStreamError};
use crate::ws_turn::TurnUsage;

/// What one turn has seen so far.
#[derive(Default)]
pub(super) struct Translator {}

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
    pub fn translate(&mut self, _event: &ClaudeEvent) -> Vec<TurnEvent> {
        Vec::new()
    }

    /// A failed Result is a typed error; the provider's text goes nowhere.
    pub fn finish(self, _result: &Value) -> Result<Finished, TurnStreamError> {
        Ok(Finished {
            text: None,
            session_id: None,
            tool_calls_count: 0,
            usage: None,
            duration_ms: None,
        })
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
        // Text that is only newlines stays empty and uses the paragraph up.
        assert_eq!(
            texts(&[tool("t1"), text("\n\n"), text("b")]),
            [json!(""), json!("b")]
        );
    }

    #[test]
    fn text_after_a_tool_result_is_left_to_the_shared_paragraph_rule() {
        let result =
            || tool_result(json!({"type": "tool_result", "tool_use_id": "t1", "content": "done"}));
        assert_eq!(texts(&[tool("t1"), result(), text("b")]), [json!("b")]);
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
