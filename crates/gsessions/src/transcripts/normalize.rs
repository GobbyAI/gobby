use gobby_core::admission::py_strip;
use serde_json::{Map, Value};

use super::parser::{CliFormat, integer};
use super::protocol::{ParsedMessage, TranscriptRecord};

const OUTPUT_FIELDS: [&str; 6] = ["output", "stdout", "stderr", "message", "error", "content"];

pub fn normalize_transcript_records(
    format: CliFormat,
    records: Vec<TranscriptRecord>,
) -> Vec<TranscriptRecord> {
    match format {
        CliFormat::Droid => collapse_droid_snapshots(records),
        CliFormat::Grok => records.into_iter().filter_map(normalize_grok).collect(),
        _ => records,
    }
}

fn collapse_droid_snapshots(records: Vec<TranscriptRecord>) -> Vec<TranscriptRecord> {
    let mut normalized = Vec::with_capacity(records.len());
    let mut records = records.into_iter().peekable();
    let mut previous = None;
    while let Some(record) = records.next() {
        if let Some(id) = records.peek().and_then(|next| snapshot_id(&record, next)) {
            let repeated = previous.as_deref() == Some(id);
            previous = Some(id.to_owned());
            let result = records.next();
            if !repeated {
                normalized.push(record);
                normalized.extend(result);
            }
        } else {
            previous = None;
            normalized.push(record);
        }
    }
    normalized
}

fn snapshot_id<'a>(call: &'a TranscriptRecord, result: &TranscriptRecord) -> Option<&'a str> {
    let (TranscriptRecord::Message(call), TranscriptRecord::Message(result)) = (call, result)
    else {
        return None;
    };
    let id = call.tool_use_id.as_deref()?;
    (call.content_type == "tool_use"
        && call.tool_name.as_deref() == Some("TodoWrite")
        && id.starts_with("droid-todo-state-")
        && result.content_type == "tool_result"
        && result.tool_use_id.as_deref() == Some(id)
        && result.tool_result.as_ref()?.get("source")?.as_str() == Some("todo_state"))
    .then_some(id)
}

fn normalize_grok(mut record: TranscriptRecord) -> Option<TranscriptRecord> {
    if let TranscriptRecord::Message(message) = &mut record
        && let Some(update) = hook_update(message)
    {
        let feedback = hook_feedback(message, update)?;
        message.role = "system".into();
        message.content = Value::String(feedback);
        message.content_type = "text".into();
        message.tool_name = None;
        message.tool_input = None;
        message.tool_result = None;
        message.tool_use_id = None;
    }
    Some(record)
}

fn hook_update(message: &ParsedMessage) -> Option<&Map<String, Value>> {
    if message.content_type != "tool_result" {
        return None;
    }
    let raw = message
        .tool_result
        .as_ref()
        .and_then(|result| result.get("raw"));
    [raw.and_then(Value::as_object), Some(&message.raw_json)]
        .into_iter()
        .flatten()
        .map(|candidate| {
            candidate
                .get("params")
                .and_then(|params| params.get("update"))
                .and_then(Value::as_object)
                .or_else(|| candidate.get("update").and_then(Value::as_object))
                .unwrap_or(candidate)
        })
        .find(|update| {
            update
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .or_else(|| update.get("type").and_then(Value::as_str))
                == Some("hook_execution")
        })
}

fn hook_feedback(message: &ParsedMessage, update: &Map<String, Value>) -> Option<String> {
    let mut parts = Vec::new();
    let mut truncated = false;
    for payload in [
        Some(update),
        update.get("result").and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        for value in OUTPUT_FIELDS.iter().filter_map(|field| payload.get(*field)) {
            truncated |= collect_text(value, &mut parts, 0);
        }
    }
    let status = first_text(
        ["status", "state", "outcome"].map(|key| update.get(key).and_then(Value::as_str)),
    );
    let mut feedback = if !parts.is_empty() {
        parts.join("\n")
    } else if hook_succeeded(update, status) {
        return None;
    } else {
        let hook = first_text([
            update.get("hook").and_then(Value::as_str),
            update.get("hookName").and_then(Value::as_str),
            message.tool_name.as_deref(),
        ])
        .unwrap_or("hook");
        match status {
            Some(status) => format!("{hook} hook execution: {status}"),
            None => format!("{hook} hook execution produced no success status"),
        }
    };
    if truncated {
        feedback.push_str("\n[truncated]");
    }
    Some(feedback)
}

fn first_text<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    values
        .into_iter()
        .flatten()
        .map(py_strip)
        .find(|text| !text.is_empty())
}

fn hook_succeeded(update: &Map<String, Value>, status: Option<&str>) -> bool {
    if let Some(success) = ["success", "ok", "passed"]
        .iter()
        .find_map(|key| update.get(*key)?.as_bool())
    {
        return success;
    }
    match status.map(str::to_lowercase).as_deref() {
        Some(
            "complete" | "completed" | "ok" | "pass" | "passed" | "success" | "successful"
            | "succeeded",
        ) => return true,
        Some(
            "blocked" | "cancelled" | "canceled" | "denied" | "error" | "errored" | "failed"
            | "failure",
        ) => return false,
        _ => {}
    }
    ["exitCode", "exit_code", "code"]
        .iter()
        .filter_map(|key| update.get(*key))
        .filter(|value| !value.is_boolean())
        .find_map(integer)
        == Some(0)
}

fn collect_text(value: &Value, parts: &mut Vec<String>, depth: usize) -> bool {
    if value.is_null() {
        return false;
    }
    if depth > 50 {
        return true;
    }
    let mut truncated = false;
    match value {
        Value::String(text) => {
            let text = py_strip(text);
            if !text.is_empty() {
                parts.push(text.to_owned());
            }
        }
        Value::Number(number) => parts.push(number.to_string()),
        Value::Array(items) => {
            for item in items {
                truncated |= collect_text(item, parts, depth + 1);
            }
        }
        Value::Object(fields) => {
            for value in std::iter::once(&"text")
                .chain(&OUTPUT_FIELDS)
                .filter_map(|key| fields.get(*key))
            {
                truncated |= collect_text(value, parts, depth + 1);
            }
        }
        _ => {}
    }
    truncated
}
