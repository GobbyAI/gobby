use std::collections::VecDeque;
use std::io::{Read, Seek};
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::parser::{ParserContext, byte_lines, dump_json, message, read_tail, text};
use super::protocol::{ParseEvent, ParsedToolEvent, TranscriptRecord};

pub fn read_current_user_prompt(reader: &mut (impl Read + Seek)) -> Option<String> {
    let (start, bytes) = read_tail(reader, 65_536).ok()?;
    let lines: Vec<_> = byte_lines(&bytes).skip(usize::from(start != 0)).collect();
    for line in lines.into_iter().rev() {
        let record: Value = serde_json::from_str(std::str::from_utf8(line).ok()?).ok()?;
        let record = record.as_object()?;
        match record.get("source").and_then(Value::as_str) {
            Some("MODEL") => return None,
            Some("USER_EXPLICIT") => {
                if record.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
                    return None;
                }
                let content = record.get("content")?.as_str()?;
                return match content.strip_prefix("<USER_REQUEST>") {
                    Some(request) => {
                        Some(py_strip(request.split_once("</USER_REQUEST>")?.0).into())
                    }
                    None => Some(content.into()),
                };
            }
            _ => {}
        }
    }
    None
}

static COMMAND_EXIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*The command exited with code (-?\d+)\.[ \t]*$")
        .expect("valid AGY exit pattern")
});

#[derive(Default)]
pub(super) struct Parser {
    pending: VecDeque<PendingCall>,
    turn_open: bool,
}

#[derive(Deserialize, Serialize)]
struct PendingCall {
    call_id: String,
    tool: String,
    #[serde(default)]
    arguments: Map<String, Value>,
}

impl Parser {
    pub(super) fn snapshot_state(&self) -> Value {
        json!({"pending_calls": self.pending, "turn_open": self.turn_open})
    }

    pub(super) fn hydrate_state(&mut self, state: &Value) {
        self.pending = state["pending_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(PendingCall {
                    call_id: item.get("call_id")?.as_str()?.into(),
                    tool: item.get("tool")?.as_str()?.into(),
                    arguments: item
                        .get("arguments")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                })
            })
            .collect();
        self.turn_open = state["turn_open"].as_bool() == Some(true);
    }

    pub(super) fn parse(
        &mut self,
        raw: &Map<String, Value>,
        context: &ParserContext,
        event: &mut ParseEvent,
    ) {
        let timestamp = context.timestamp(text(raw, "created_at"));
        let index = event.parsed_index;
        let source = text(raw, "source");
        let kind = text(raw, "type");
        match (source, kind) {
            (Some("SYSTEM" | "SYSTEM_SDK"), Some(_)) => {}
            (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
                self.complete_turn(raw, &timestamp, event);
                if let Some(content) = text(raw, "content").filter(|content| !content.is_empty()) {
                    self.turn_open = true;
                    event.records.push(TranscriptRecord::Message(message(
                        index, "user", "text", content, &timestamp, raw,
                    )));
                }
            }
            (Some("MODEL"), Some("PLANNER_RESPONSE")) => {
                self.planner(raw, context, &timestamp, event)
            }
            (Some("MODEL"), Some(kind)) => {
                if let Some(result) = self.tool_result(raw, kind, &timestamp) {
                    event.records.push(TranscriptRecord::ToolEvent(result));
                }
            }
            _ => {
                let label = |value: Option<&str>| {
                    value
                        .filter(|value| !value.is_empty())
                        .unwrap_or("<missing>")
                        .to_owned()
                };
                let label = format!("{}/{}", label(source), label(kind));
                let session = context
                    .session_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .unwrap_or("unknown");
                // The record can hold anything a user typed: log its type name and size only.
                let size = dump_json(&Value::Object(raw.clone()), gobby_core::json::PYTHON).len();
                tracing::info!(target: "gobby.parser_error.agy", "[{timestamp}] line:{index} session:{session} — Unknown block type: {label} ({size} bytes)");
                event.records.push(TranscriptRecord::Message(message(
                    index,
                    "system",
                    "unmodeled_record",
                    label,
                    &timestamp,
                    raw,
                )));
            }
        }
    }

    fn planner(
        &mut self,
        raw: &Map<String, Value>,
        context: &ParserContext,
        timestamp: &str,
        event: &mut ParseEvent,
    ) {
        for (key, kind) in [("thinking", "thinking"), ("content", "text")] {
            if let Some(content) = text(raw, key).filter(|content| !content.is_empty()) {
                event.records.push(TranscriptRecord::Message(message(
                    event.parsed_index,
                    "assistant",
                    kind,
                    content,
                    timestamp,
                    raw,
                )));
            }
        }
        let conversation = context
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or("agy");
        let step = raw
            .get("step_index")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let decode = context
            .path
            .as_deref()
            .and_then(std::path::Path::file_name)
            .is_some_and(|name| name == "transcript.jsonl");
        let mut called = false;
        let mut terminal = false;
        for (ordinal, tool) in raw
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(tool) = tool.as_object() else {
                continue;
            };
            let name = text(tool, "name").unwrap_or("tool");
            let arguments = tool_arguments(tool.get("args"), decode);
            called = true;
            terminal |= terminal_call(name, &arguments);
            let call_id = format!("{conversation}:{step}:{ordinal}");
            let tool = tool_name(name).to_owned();
            event
                .records
                .push(TranscriptRecord::ToolEvent(ParsedToolEvent {
                    phase: "begin".into(),
                    call_id: Some(call_id.clone()),
                    tool: Some(tool.clone()),
                    arguments: arguments.clone(),
                    timestamp: timestamp.into(),
                    raw_json: raw.clone(),
                    ..ParsedToolEvent::default()
                }));
            self.pending.push_back(PendingCall {
                call_id,
                tool,
                arguments,
            });
        }
        if !called || terminal {
            self.complete_turn(raw, timestamp, event);
        }
    }

    fn complete_turn(&mut self, raw: &Map<String, Value>, timestamp: &str, event: &mut ParseEvent) {
        if std::mem::take(&mut self.turn_open) {
            event.records.push(TranscriptRecord::Message(message(
                event.parsed_index,
                "assistant",
                "turn_completed",
                "",
                timestamp,
                raw,
            )));
        }
    }

    fn tool_result(
        &mut self,
        raw: &Map<String, Value>,
        kind: &str,
        timestamp: &str,
    ) -> Option<ParsedToolEvent> {
        let pending = self.pending.pop_front()?;
        let content = text(raw, "content").unwrap_or_default();
        let status = text(raw, "status").unwrap_or("DONE");
        let mut result = json!({"content": content, "agy_status": status, "result_type": kind});
        let exit_code = parse_agy_command_exit(content);
        match (status, exit_code) {
            ("RUNNING", _) => {
                result["status"] = json!("RUNNING");
                result["unknown_reason"] = json!("nonterminal");
            }
            ("ERROR", Some(0)) => result["unknown_reason"] = json!("conflicting_outcomes"),
            (_, Some(code)) => result["exit_code"] = json!(code),
            (_, None) if pending.tool == "Bash" => result["unknown_reason"] = json!("unstructured"),
            _ => {}
        }
        Some(ParsedToolEvent {
            phase: "end".into(),
            call_id: Some(pending.call_id),
            tool: Some(pending.tool),
            arguments: pending.arguments,
            timestamp: timestamp.into(),
            raw_json: raw.clone(),
            result: Some(result),
            ..ParsedToolEvent::default()
        })
    }
}

/// The exit code an AGY command result states on its own
/// `The command exited with code N.` line, or `None` when no line states one.
pub fn parse_agy_command_exit(content: &str) -> Option<i64> {
    super::parser::parse_decimal(COMMAND_EXIT.captures(content)?.get(1)?.as_str())
}

fn tool_name(name: &str) -> &str {
    match name {
        "list_dir" => "Ls",
        "run_command" => "Bash",
        "view_file" => "Read",
        "find_by_name" => "Glob",
        "write_to_file" => "Write",
        "replace_file_content" => "Edit",
        "grep_search" => "Grep",
        "call_mcp_tool" => "mcp__gobby__call_tool",
        _ => name,
    }
}

fn decode_argument(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_else(|| value.clone())
}

fn tool_arguments(value: Option<&Value>, decode: bool) -> Map<String, Value> {
    let Some(value) = value else {
        return Map::new();
    };
    let decoded = if decode {
        match value {
            Value::Object(arguments) => Value::Object(
                arguments
                    .iter()
                    .map(|(key, value)| (key.clone(), decode_argument(value)))
                    .collect(),
            ),
            _ => decode_argument(value),
        }
    } else {
        value.clone()
    };
    let mut arguments = match decoded {
        Value::Object(arguments) => arguments,
        Value::Null => Map::new(),
        value => Map::from_iter([("input".into(), value)]),
    };
    if !arguments.contains_key("command")
        && let Some(command) = text(&arguments, "CommandLine")
    {
        arguments.insert("command".into(), command.into());
    }
    arguments
}

fn terminal_call(name: &str, arguments: &Map<String, Value>) -> bool {
    match name {
        "mcp__gobby-agents__end_agent_run" => true,
        "mcp__gobby__call_tool" => ends_agent_run(arguments),
        "call_mcp_tool" => match (text(arguments, "ServerName"), text(arguments, "ToolName")) {
            (Some("gobby-agents"), Some("end_agent_run")) => true,
            (Some("gobby"), Some("call_tool")) => arguments
                .get("Arguments")
                .map(decode_argument)
                .and_then(|value| value.as_object().map(ends_agent_run))
                .unwrap_or_else(|| ends_agent_run(arguments)),
            (Some(server), Some(tool)) if !server.is_empty() && !tool.is_empty() => false,
            _ => ends_agent_run(arguments),
        },
        _ => false,
    }
}

fn ends_agent_run(arguments: &Map<String, Value>) -> bool {
    text(arguments, "server_name") == Some("gobby-agents")
        && text(arguments, "tool_name") == Some("end_agent_run")
}

#[cfg(test)]
mod tests {
    use super::parse_agy_command_exit;

    #[test]
    fn exit_sentence_is_anchored_per_line() {
        assert_eq!(
            parse_agy_command_exit("text\n\tThe command exited with code -٧.\n"),
            Some(-7)
        );
        assert_eq!(
            parse_agy_command_exit("The command exited with code 0."),
            Some(0)
        );
        assert_eq!(
            parse_agy_command_exit("text: The command exited with code 0.\n"),
            None
        );
        assert_eq!(
            parse_agy_command_exit("The command exited with code 0.\r\n"),
            None
        );
    }
}
