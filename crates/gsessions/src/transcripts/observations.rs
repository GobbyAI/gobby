use std::collections::HashSet;

use gobby_core::json::{CANONICAL, Json, dumps};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::protocol::TranscriptRecord;
use super::render_blocks::skip_render;
use super::tool_activity::classify_tool;

const MAX_KEYS: usize = 50;
const MAX_OBJECT_ITEMS: usize = 20;
const MAX_LIST_ITEMS: usize = 8;
const MAX_STRING_CHARS: usize = 240;
const MAX_DEPTH: usize = 3;
const SENSITIVE_PARTS: [&str; 6] = [
    "api_key",
    "authorization",
    "cookie",
    "password",
    "secret",
    "token",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptObservation {
    pub source: String,
    pub kind: String,
    pub name: String,
    pub server_name: String,
    pub tool_type: String,
    pub source_ref: String,
    pub source_line: usize,
    pub sample_keys: Vec<String>,
    pub sample_hash: String,
    pub sample: Value,
}

pub fn collect_observations(
    _session_id: Option<&str>,
    source: &str,
    records: &[TranscriptRecord],
) -> Vec<TranscriptObservation> {
    let mut seen = HashSet::new();
    let mut observations = Vec::new();
    for record in records {
        let TranscriptRecord::Message(message) = record else {
            continue;
        };
        let raw = &message.raw_json;
        let (kind, name, server, tool_type, sample) = match message.content_type.as_str() {
            "unmodeled_record" => (
                "block_type",
                message.content.as_str().unwrap_or("<missing>"),
                None,
                "",
                raw,
            ),
            "tool_use" | "mcp_tool_use" => {
                let name = message.tool_name.as_deref().unwrap_or_default();
                if matches!(name, "" | "unknown" | "unknown_result") {
                    continue;
                }
                let input = message.tool_input.clone().map(Value::Object);
                let (tool_type, server) = classify_tool(Some(name), input.as_ref());
                if tool_type != "unknown" && server.as_deref() != Some("unknown") {
                    continue;
                }
                let sample = message
                    .tool_input
                    .as_ref()
                    .filter(|input| !input.is_empty())
                    .unwrap_or(raw);
                ("tool_name", name, server, tool_type, sample)
            }
            "text"
            | "thinking"
            | "tool_reference"
            | "image"
            | "document"
            | "compaction_summary"
            | "web_search_tool_result"
            | "tool_result"
            | "mcp_tool_result" => continue,
            content_type if skip_render(content_type) => continue,
            content_type => ("block_type", content_type, None, "", raw),
        };
        let source = message
            .source
            .as_deref()
            .filter(|source| !source.is_empty())
            .unwrap_or(source);
        let source = if source.is_empty() { "unknown" } else { source };
        let source_line = message.source_line.unwrap_or(message.index);
        let source_ref = message
            .source_ref
            .as_deref()
            .filter(|reference| !reference.is_empty())
            .map_or_else(|| source_line.to_string(), str::to_owned);
        let mut keys: Vec<_> = sample.keys().cloned().collect();
        keys.sort_unstable();
        keys.truncate(MAX_KEYS);
        let sample = Value::Object(sample.clone());
        let shape = json!({"version": "unmodeled-observation-sample-v2", "structure": bound(&sample, 0, false)});
        let encoded = dumps(&Json::from(&shape), CANONICAL)
            .expect("sample structure contains only JSON scalars and containers");
        let sample_hash = format!("{:x}", Sha256::digest(encoded.as_bytes()));
        let server = server.unwrap_or_default();
        if seen.insert((
            source,
            kind,
            name,
            server.clone(),
            tool_type,
            source_ref.clone(),
            sample_hash.clone(),
        )) {
            observations.push(TranscriptObservation {
                source: source.into(),
                kind: kind.into(),
                name: name.into(),
                server_name: server,
                tool_type: tool_type.into(),
                source_ref,
                source_line,
                sample_keys: keys,
                sample_hash,
                sample: bound(&sample, 0, true),
            });
        }
    }
    observations
}

fn bound(value: &Value, depth: usize, redact: bool) -> Value {
    if depth >= MAX_DEPTH {
        return shape(value).into();
    }
    match value {
        Value::Object(fields) => {
            let mut pairs: Vec<_> = fields.iter().collect();
            pairs.sort_unstable_by_key(|(key, _)| *key);
            let mut bounded: serde_json::Map<_, _> = pairs
                .into_iter()
                .take(MAX_OBJECT_ITEMS)
                .map(|(key, value)| {
                    let value = if redact
                        && SENSITIVE_PARTS
                            .iter()
                            .any(|part| key.to_lowercase().contains(part))
                    {
                        "[redacted]".into()
                    } else {
                        bound(value, depth + 1, redact)
                    };
                    (key.clone(), value)
                })
                .collect();
            if fields.len() > MAX_OBJECT_ITEMS {
                bounded.insert(
                    "...".into(),
                    format!("{} more keys", fields.len() - MAX_OBJECT_ITEMS).into(),
                );
            }
            Value::Object(bounded)
        }
        Value::Array(items) => {
            let mut bounded: Vec<_> = items
                .iter()
                .take(MAX_LIST_ITEMS)
                .map(|item| bound(item, depth + 1, redact))
                .collect();
            if !redact {
                return json!({"type": "list", "length": items.len(), "items": bounded});
            }
            if items.len() > MAX_LIST_ITEMS {
                bounded.push(format!("... {} more items", items.len() - MAX_LIST_ITEMS).into());
            }
            Value::Array(bounded)
        }
        _ if !redact => shape(value).into(),
        Value::String(text) => {
            if let Some((end, _)) = text.char_indices().nth(MAX_STRING_CHARS) {
                format!("{}...<truncated:{}>", &text[..end], text.chars().count()).into()
            } else {
                value.clone()
            }
        }
        _ => value.clone(),
    }
}

fn shape(value: &Value) -> String {
    match value {
        Value::Object(fields) => return format!("<dict:{}>", fields.len()),
        Value::Array(items) => return format!("<list:{}>", items.len()),
        Value::Null => "<NoneType>",
        Value::Bool(_) => "<bool>",
        Value::String(_) => "<str>",
        Value::Number(number) if number.is_f64() => "<float>",
        Value::Number(_) => "<int>",
    }
    .into()
}
