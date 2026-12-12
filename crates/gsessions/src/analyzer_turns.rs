//! Provider transcript records projected into analyzer turns.

use std::collections::{BTreeMap, HashMap, VecDeque};

use gobby_core::json::{CANONICAL, PYTHON, Style};
use serde_json::{Map, Value, json};

use crate::open_tool_errors::python_str;
use crate::transcripts::codex_items::normalize_command_execution;
use crate::transcripts::parser::{CliFormat, TranscriptParser, dump_json};
use crate::transcripts::protocol::{ParsedMessage, TranscriptRecord};
use crate::transcripts::tool_activity::{
    ToolActivityEntry, canonical_tool_name, codex_item_activity, commit_outcome, commit_producing,
    escape_ledger_text, pending_exec,
};

const RESULT_CHARS: usize = 500;

/// Parse `records` and rebuild them as Claude-shaped turns, one per record that has content.
/// Tool output is kept only for errors and commits.
pub fn analyzer_turns(format: CliFormat, records: &[Value]) -> Vec<Value> {
    let mut lines = String::new();
    for record in records {
        lines.push_str(&record.to_string());
        lines.push('\n');
    }
    // Timestamps are not kept, so a record without one needs no real clock.
    let clock = || chrono::DateTime::UNIX_EPOCH;
    let mut parser = TranscriptParser::new(format, None, None, clock);
    let mut adapter = Adapter::default();
    for event in parser.parse_events(&lines, 0) {
        let record = event.raw_line_no;
        for parsed in &event.records {
            if let TranscriptRecord::Message(message) = parsed {
                adapter.message(record, message);
            }
        }
        for outcome in event.codex_exec_outcomes {
            if let Some((outer, _)) = outcome.identity.rsplit_once(':') {
                adapter.drop_outer_exec(outer);
            }
            let input = Map::from_iter([("command".into(), outcome.command.into())]);
            let output = outcome.result.get("output").unwrap_or(&Value::Null);
            let call = adapter.call(record, "Bash".into(), input, outcome.identity);
            adapter.result(record, Some(call), None, output, &outcome.result);
        }
    }
    if format == CliFormat::Codex
        && let Some(items) = codex_item_activity(records)
    {
        adapter.codex_items(records, items);
    }
    adapter.into_turns()
}

struct Call {
    record: usize,
    name: String,
    input: Map<String, Value>,
    id: String,
    /// The call's blocks, as their record and block number.
    blocks: Vec<(usize, usize)>,
}

#[derive(Default)]
struct Turn {
    role: &'static str,
    /// Block number to block. Numbers only grow, so this keeps insertion order.
    blocks: BTreeMap<usize, Value>,
}

#[derive(Default)]
struct Adapter {
    turns: BTreeMap<usize, Turn>,
    next_block: usize,
    calls: BTreeMap<usize, Call>,
    next_call: usize,
    calls_by_id: HashMap<String, usize>,
    user_records: Vec<usize>,
}

/// A call's user turn, its name and its comparable input.
type CallKey = (Option<usize>, String, String);

impl Adapter {
    fn message(&mut self, record: usize, message: &ParsedMessage) {
        match message.content_type.as_str() {
            "text" => {
                let role = match message.role.as_str() {
                    "user" => "user",
                    "assistant" => "assistant",
                    _ => return,
                };
                if role == "user" && self.user_records.last() != Some(&record) {
                    self.user_records.push(record);
                }
                let text = content_text(&message.content);
                self.block(record, role, json!({"type": "text", "text": text}));
            }
            "tool_use" => {
                let raw = Value::Object(message.tool_input.clone().unwrap_or_default());
                let tool_name = message.tool_name.as_deref();
                let (name, input) = match pending_exec(tool_name, &raw) {
                    Some(command) => (
                        "Bash".into(),
                        Map::from_iter([("command".into(), command.into())]),
                    ),
                    None => canonical_tool_name(tool_name, &raw),
                };
                let id = message
                    .tool_use_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("tool-{record}-{}", self.calls.len()));
                self.call(record, name, input, id);
            }
            "tool_result" => {
                let id = message.tool_use_id.as_deref().unwrap_or_default();
                let call = self.calls_by_id.get(id).copied();
                let empty = Map::new();
                let result = message.tool_result.as_ref().unwrap_or(&empty);
                self.result(record, call, Some(id), &message.content, result);
            }
            _ => {}
        }
    }

    fn block(&mut self, record: usize, role: &'static str, block: Value) -> (usize, usize) {
        let number = self.next_block;
        self.next_block += 1;
        let turn = self.turns.entry(record).or_default();
        if role == "user" || turn.role.is_empty() {
            turn.role = role;
        }
        turn.blocks.insert(number, block);
        (record, number)
    }

    fn call(
        &mut self,
        record: usize,
        name: String,
        input: Map<String, Value>,
        id: String,
    ) -> usize {
        let block = json!({"type": "tool_use", "name": name, "input": input, "id": id});
        let block = self.block(record, "assistant", block);
        let number = self.next_call;
        self.next_call += 1;
        self.calls_by_id.insert(id.clone(), number);
        self.calls.insert(
            number,
            Call {
                record,
                name,
                input,
                id,
                blocks: vec![block],
            },
        );
        number
    }

    /// Add a result block. `id` names the call when `call` is unknown.
    fn result(
        &mut self,
        record: usize,
        call: Option<usize>,
        id: Option<&str>,
        content: &Value,
        result: &Map<String, Value>,
    ) {
        let error = result_error(result);
        let known = call.and_then(|call| self.calls.get(&call));
        let kept = match &error {
            Some(error) => bounded(error),
            None if known.is_some_and(|call| commit_producing(&call.name, &call.input)) => {
                bounded(&result_content(content, result))
            }
            None => String::new(),
        };
        let id = id
            .or(known.map(|call| call.id.as_str()))
            .unwrap_or_default();
        self.result_block(record, call, id.to_owned(), kept, error.is_some());
    }

    fn result_block(
        &mut self,
        record: usize,
        call: Option<usize>,
        id: String,
        content: String,
        failed: bool,
    ) {
        let block = json!({
            "type": "tool_result",
            "tool_use_id": id,
            "content": content,
            "is_error": failed,
        });
        let block = self.block(record, "user", block);
        if let Some(call) = call.and_then(|call| self.calls.get_mut(&call)) {
            // Only the newest result belongs to the call.
            call.blocks.truncate(1);
            call.blocks.push(block);
        }
    }

    fn remove(&mut self, call: usize) {
        let Some(call) = self.calls.remove(&call) else {
            return;
        };
        for (record, number) in call.blocks {
            if let Some(turn) = self.turns.get_mut(&record) {
                turn.blocks.remove(&number);
            }
        }
    }

    /// A shell command found inside a Codex exec call replaces the wrapper's own call.
    fn drop_outer_exec(&mut self, outer: &str) {
        let is_shell = |call: &usize| self.calls.get(call).is_some_and(|call| call.name == "Bash");
        if let Some(call) = self.calls_by_id.get(outer).copied().filter(is_shell) {
            self.remove(call);
            self.calls_by_id.remove(outer);
        }
    }

    /// Add completed Codex items, each replacing the oldest equal call of the same user turn.
    fn codex_items(&mut self, records: &[Value], items: Vec<ToolActivityEntry>) {
        let mut candidates: HashMap<CallKey, VecDeque<usize>> = HashMap::new();
        for (number, call) in &self.calls {
            if let Some(key) = self.key(call.record, &call.name, &call.input) {
                candidates.entry(key).or_default().push_back(*number);
            }
        }
        for (ordinal, item) in items.into_iter().enumerate() {
            let Some(record) = item.record_index else {
                continue;
            };
            let key = self.key(record, &item.tool_name, &item.tool_input);
            let replaced = key
                .as_ref()
                .and_then(|key| candidates.get_mut(key)?.pop_front());
            if let Some(replaced) = replaced {
                self.remove(replaced);
            }
            let is_file_change =
                item.tool_name == "apply_patch" && item.tool_input.contains_key("file_path");
            let result = (item.resolved && !is_file_change)
                .then(|| item_result(&item, &records[record]["payload"]["item"]));
            let id = format!("codex-item-{record}-{ordinal}");
            let call = self.call(record, item.tool_name, item.tool_input, id.clone());
            if let Some(result) = result {
                self.result_block(record, Some(call), id, result, item.error.is_some());
            }
            if let Some(key) = key {
                candidates.entry(key).or_default().push_back(call);
            }
        }
    }

    fn key(&self, record: usize, name: &str, input: &Map<String, Value>) -> Option<CallKey> {
        let comparable = if name == "Bash" {
            comparable(input.get("command").unwrap_or(&Value::Null))
        } else if name.starts_with("mcp ") {
            Value::Object(
                input
                    .iter()
                    .map(|(k, v)| (k.clone(), comparable(v)))
                    .collect(),
            )
        } else {
            return None;
        };
        let users = self.user_records.partition_point(|user| *user <= record);
        let owner = users.checked_sub(1).map(|last| self.user_records[last]);
        Some((owner, name.to_owned(), dump_json(&comparable, CANONICAL)))
    }

    fn into_turns(self) -> Vec<Value> {
        self.turns
            .into_values()
            .filter(|turn| !turn.blocks.is_empty())
            .map(|turn| {
                let blocks: Vec<_> = turn.blocks.into_values().collect();
                json!({
                    "type": turn.role,
                    "message": {"role": turn.role, "content": blocks},
                })
            })
            .collect()
    }
}

/// Python compares inputs by value, where `1`, `1.0` and `True` are equal.
fn comparable(value: &Value) -> Value {
    match value {
        Value::Bool(flag) => u8::from(*flag).into(),
        Value::Number(number) => match number.as_f64().filter(|_| number.is_f64()) {
            Some(float) if float.fract() == 0.0 && float.abs() < 9e15 => (float as i64).into(),
            _ => value.clone(),
        },
        Value::Array(items) => items.iter().map(comparable).collect(),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), comparable(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// The kept result of a completed Codex item: its error, or what it says about a commit.
fn item_result(entry: &ToolActivityEntry, item: &Value) -> String {
    if let Some(error) = &entry.error {
        return bounded(error);
    }
    if !commit_producing(&entry.tool_name, &entry.tool_input) {
        return String::new();
    }
    let text = if entry.tool_name == "Bash" {
        normalize_command_execution(item).map(|outcome| outcome.output)
    } else {
        let input = Value::Object(entry.tool_input.clone());
        commit_outcome(&entry.tool_name, &input, None)
    };
    bounded(&text.unwrap_or_default())
}

fn bounded(text: &str) -> String {
    escape_ledger_text(text)
        .chars()
        .take(RESULT_CHARS)
        .collect()
}

fn result_content(content: &Value, result: &Map<String, Value>) -> String {
    std::iter::once(content)
        .chain(
            ["output", "content", "message", "error"]
                .iter()
                .filter_map(|key| result.get(*key)),
        )
        .map(content_text)
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn content_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Array(items) => items
            .iter()
            .map(content_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(fields) => ["text", "output", "content", "message", "error"]
            .iter()
            .filter_map(|key| fields.get(*key))
            .map(content_text)
            .find(|text| !text.is_empty())
            .unwrap_or_else(|| {
                let sorted = Style {
                    sort_keys: true,
                    ..PYTHON
                };
                dump_json(value, sorted)
            }),
        _ => python_str(value),
    }
}

fn result_error(result: &Map<String, Value>) -> Option<String> {
    let flag = |key: &str, value: bool| result.get(key) == Some(&Value::Bool(value));
    // A structured status is no failure. Only text names one.
    let status = result.get("status").and_then(Value::as_str);
    let failed = matches!(status, Some("error" | "cancelled" | "failed"))
        || flag("is_error", true)
        || flag("isError", true)
        || flag("success", false)
        || result.get("error").is_some_and(|error| !error.is_null());
    if !failed {
        return result.get("output")?.as_object().and_then(result_error);
    }
    let text = ["error", "message", "output", "content"]
        .iter()
        .filter_map(|key| result.get(*key))
        .map(content_text)
        .find(|text| !text.is_empty());
    text.or_else(|| {
        status
            .filter(|status| !status.is_empty())
            .map(str::to_owned)
    })
    .or_else(|| Some("failed".into()))
}
