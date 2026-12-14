//! The current conversation and its last messages, read from provider records.

use std::collections::HashSet;

use gobby_core::admission::py_strip;
use serde_json::{Value, json};

use super::claude_records::py_string;
use super::parser::{CliFormat, truthy};
use super::protocol_text::is_instruction_dump;
use super::{codex, droid, grok};

const GROK_REPLY_CHARS: usize = 4_000;

/// The records after the last `/clear`. Only Claude transcripts carry that boundary.
pub(crate) fn turns_since_clear(format: CliFormat, records: &[Value]) -> Vec<Value> {
    if format != CliFormat::Claude {
        return records.to_vec();
    }
    let start = records
        .iter()
        .rposition(is_clear)
        .map_or(0, |index| index + 1);
    let mut turns = records[start..].to_vec();
    drop_orphan_results(&mut turns);
    turns
}

fn is_clear(record: &Value) -> bool {
    record["type"] == "user"
        && record["message"]["content"].as_str().is_some_and(|text| {
            text.contains("<command-message>clear</command-message>")
                && text.contains("<command-name>/clear</command-name>")
        })
}

/// Drop tool results whose tool call is before the boundary.
fn drop_orphan_results(turns: &mut [Value]) {
    let calls: HashSet<String> = turns
        .iter()
        .filter_map(|turn| turn["message"]["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| block["id"].as_str().map(str::to_owned))
        .collect();
    for turn in turns {
        if let Some(blocks) = turn
            .pointer_mut("/message/content")
            .and_then(Value::as_array_mut)
        {
            blocks.retain(|block| {
                block["type"] != "tool_result"
                    || block["tool_use_id"]
                        .as_str()
                        .is_none_or(|id| id.is_empty() || calls.contains(id))
            });
        }
    }
}

/// Whether a Codex record is an instruction dump that Codex sent as a chat message.
pub(crate) fn is_codex_instruction_dump(record: &Value) -> bool {
    codex_message(record).is_some_and(|(_, text)| is_instruction_dump(&text))
}

/// The last `pairs` pairs of user and assistant text as `{role, content}`, oldest first.
pub(crate) fn last_messages(format: CliFormat, records: &[Value], pairs: usize) -> Vec<Value> {
    let newest_first = records.iter().rev();
    let mut messages: Vec<_> = match format {
        CliFormat::Claude => newest_first
            .filter_map(claude_message)
            .take(pairs * 2)
            .collect(),
        CliFormat::Codex => newest_first
            .filter_map(codex_message)
            .filter(|(_, text)| !is_instruction_dump(text))
            .take(pairs * 2)
            .collect(),
        CliFormat::Droid => newest_first
            .filter_map(droid_message)
            .take(pairs * 2)
            .collect(),
        CliFormat::Agy => newest_first
            .filter_map(agy_message)
            .take(pairs * 2)
            .collect(),
        CliFormat::Grok => grok_messages(records, pairs * 2),
    };
    messages.reverse();
    messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect()
}

type Message = (&'static str, String);

fn chat_role(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "user" => Some("user"),
        "assistant" => Some("assistant"),
        _ => None,
    }
}

fn claude_message(record: &Value) -> Option<Message> {
    let attachment = &record["attachment"];
    if attachment["type"] == "queued_command"
        && let Some(prompt) = attachment["prompt"].as_str().map(py_strip)
        && !prompt.is_empty()
    {
        return Some(("user", prompt.to_owned()));
    }
    let message = record.get("message")?;
    let role = chat_role(&message["role"])?;
    let content = match message.get("content")? {
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .map(|block| block["text"].as_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" "),
        content => py_string(content),
    };
    let content = py_strip(&content);
    (!content.is_empty()).then(|| (role, content.to_owned()))
}

fn codex_message(record: &Value) -> Option<Message> {
    let payload = &record["payload"];
    if record["type"] != "response_item" || payload["type"] != "message" {
        return None;
    }
    let role = chat_role(&payload["role"])?;
    Some((role, codex::extract_text(payload.get("content"))))
}

fn droid_message(record: &Value) -> Option<Message> {
    if record["type"] != "message" {
        return None;
    }
    let message = &record["message"];
    let role = chat_role(&message["role"])?;
    let parts: Vec<_> = message["content"]
        .as_array()?
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .map(|text| match role {
            "user" => droid::strip_injected_blocks(text),
            _ => text.to_owned(),
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| (role, parts.join("\n\n")))
}

fn agy_message(record: &Value) -> Option<Message> {
    let role = match (record["source"].as_str()?, record["type"].as_str()?) {
        ("USER_EXPLICIT", "USER_INPUT") => "user",
        ("MODEL", "PLANNER_RESPONSE") => "assistant",
        _ => return None,
    };
    let content = record["content"].as_str().filter(|text| !text.is_empty())?;
    Some((role, content.to_owned()))
}

fn grok_update(record: &Value) -> Option<&Value> {
    [&record["params"]["update"], &record["update"]]
        .into_iter()
        .find(|update| update.is_object())
}

fn ends_grok_turn(record: &Value) -> bool {
    grok_update(record).is_some_and(|update| {
        let kind = Some(&update["sessionUpdate"]).filter(|kind| truthy(kind));
        kind.unwrap_or(&update["type"]) == "turn_completed"
    })
}

/// Grok's messages, newest first. Whole turns are taken until `wanted` messages are found.
fn grok_messages(records: &[Value], wanted: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    for turn in records
        .split_inclusive(ends_grok_turn)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        messages.extend(grok_turn_messages(turn).into_iter().rev());
        if messages.len() >= wanted {
            break;
        }
    }
    messages
}

fn grok_turn_messages(turn: &[Value]) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    let mut reply = String::new();
    let mut unanswered = false;
    for update in turn.iter().filter_map(grok_update) {
        let text = || grok::extract_text(update.get("content"));
        match update["sessionUpdate"].as_str() {
            Some("user_message_chunk") => {
                if !reply.is_empty() {
                    messages.push(("assistant", std::mem::take(&mut reply)));
                }
                messages.push(("user", text()));
                unanswered = true;
            }
            Some("agent_message_chunk") => {
                let room = GROK_REPLY_CHARS.saturating_sub(reply.chars().count());
                reply.extend(text().chars().take(room));
                unanswered &= reply.is_empty();
            }
            _ => {}
        }
    }
    if !reply.is_empty() || unanswered {
        messages.push(("assistant", reply));
    }
    messages
}
