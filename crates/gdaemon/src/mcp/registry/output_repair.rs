//! Dormant OpenAPI output repair for the native MCP reply path.

mod schema;
mod value;

use gobby_core::json::{Json, MAX_DEPTH, PYTHON, dumps};
use serde_json::{Map, Value, json};

use crate::mcp::py_text;
use crate::mcp_client::{McpOp, McpReply};

pub use schema::SchemaIndex;
use schema::{primary_type, resolve};
use value::{Repair, Report};

#[cfg(test)]
mod tests;

const DEVIATIONS: &str = "schema_deviations";
const TRUNCATED: &str = "schema_deviations_truncated";
// Bound traversal before cloning a supplied result, including parts the schema never visits.
const MAX_REPLY_VALUES: usize = 250_000;

/// Output validation selected by the admitted template instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputValidation {
    Off,
    Strict,
    Repair(NullPolicy),
}

impl OutputValidation {
    /// Values come from the admitted instance whose OpenAPI document the caller resolved.
    pub fn from_instance_values(values: &Value) -> Self {
        match values.get("output_validation").and_then(Value::as_str) {
            Some("strict") => Self::Strict,
            Some("repair") => {
                let policy = match values.get("repair_null_policy").and_then(Value::as_str) {
                    Some("empty") => NullPolicy::Empty,
                    _ => NullPolicy::Drop,
                };
                Self::Repair(policy)
            }
            _ => Self::Off,
        }
    }
}

/// Treatment of unexpected nulls during repair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullPolicy {
    Drop,
    Empty,
}

/// Repairs successful call-tool replies with the admitted instance's optional schema index.
/// Source admission, loading, caching and scheduling large replies are caller duties.
pub fn repair_reply(
    mut reply: McpReply,
    op: McpOp,
    tool: &str,
    mode: OutputValidation,
    index: Option<&SchemaIndex>,
) -> McpReply {
    if let (
        McpOp::CallTool,
        OutputValidation::Repair(policy),
        Some(index),
        McpReply::Ok { result, .. },
    ) = (op, mode, index, &mut reply)
        && let Some(schema) = index.schema_for(tool)
        && let Some(repaired) = repair_result(result, schema, index.document(), policy)
    {
        *result = repaired;
    }
    reply
}

fn repair_result(
    original: &Value,
    schema: &Value,
    document: &Value,
    policy: NullPolicy,
) -> Option<Value> {
    let original = original.as_object()?;
    let mut remaining = MAX_REPLY_VALUES;
    if !matches!(original.get("isError"), None | Some(Value::Bool(false)))
        || !original
            .values()
            .all(|value| bounded_reply(value, 1, &mut remaining))
    {
        return None;
    }
    let mut repair = Repair::new(document, policy);
    let structured_original = original
        .get("structuredContent")
        .filter(|value| value.is_object());
    let mut structured = structured_original.cloned();
    if let Some(structured) = structured.as_mut() {
        let resolved = resolve(schema, document);
        if wrapped_result(structured)
            && (primary_type(resolved) != Some("object")
                || resolved
                    .get("properties")
                    .and_then(|properties| properties.get("result"))
                    .is_none())
        {
            repair.root(structured.get_mut("result")?, schema).ok()?;
        } else {
            repair.root(structured, schema).ok()?;
        }
    }

    let mut changes = Vec::new();
    let mut mirrored_text = None;
    if let Some(content) = original.get("content").and_then(Value::as_array) {
        for (position, item) in content.iter().enumerate() {
            let Some(mut payload) = text_payload(item) else {
                continue;
            };
            if !bounded_reply(&payload, 1, &mut remaining) {
                return None;
            }
            if let (Some(before), Some(after)) = (structured_original, structured.as_ref())
                && !wrapped_result(before)
                && py_text::equal(before, &payload)
            {
                if !repair.report.deviations.is_empty() {
                    if mirrored_text.is_none() {
                        mirrored_text = Some(python_json(after)?);
                    }
                    changes.push((position, mirrored_text.as_ref()?.clone()));
                }
                continue;
            }
            let saved_report = structured
                .as_ref()
                .map(|_| std::mem::take(&mut repair.report));
            let keep = repair.root(&mut payload, schema).ok()?;
            if keep && !repair.report.deviations.is_empty() {
                changes.push((position, python_json(&payload)?));
            }
            if let Some(saved) = saved_report {
                repair.report = saved;
            }
        }
    }
    if repair.report.deviations.is_empty() {
        return None;
    }

    let mut updated = original.clone();
    if let Some(mut structured) = structured {
        append_report(structured.as_object_mut()?, repair.report);
        updated.insert("structuredContent".into(), structured);
        if !changes.is_empty() {
            let content = updated.get_mut("content")?.as_array_mut()?;
            update_text(content, changes)?;
        }
    } else {
        let content = updated.get_mut("content")?.as_array_mut()?;
        update_text(content, changes)?;
        let mut report = Map::new();
        append_report(&mut report, repair.report);
        let text = python_json(&Value::Object(report))?;
        content.push(json!({"type": "text", "text": text}));
    }
    Some(Value::Object(updated))
}

fn bounded_reply(value: &Value, depth: usize, remaining: &mut usize) -> bool {
    if depth > MAX_DEPTH || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match value {
        Value::Array(items) => items
            .iter()
            .all(|item| bounded_reply(item, depth + 1, remaining)),
        Value::Object(map) => map
            .values()
            .all(|item| bounded_reply(item, depth + 1, remaining)),
        _ => true,
    }
}

fn wrapped_result(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.contains_key("result"))
}

fn text_payload(item: &Value) -> Option<Value> {
    if item.get("type")?.as_str()? != "text" {
        return None;
    }
    serde_json::from_str(item.get("text")?.as_str()?).ok()
}

fn update_text(content: &mut [Value], changes: Vec<(usize, String)>) -> Option<()> {
    for (position, text) in changes {
        content
            .get_mut(position)?
            .as_object_mut()?
            .insert("text".into(), Value::String(text));
    }
    Some(())
}

fn append_report(target: &mut Map<String, Value>, report: Report) {
    target.insert(DEVIATIONS.into(), Value::Array(report.deviations));
    if report.truncated > 0 {
        target.insert(TRUNCATED.into(), json!(report.truncated));
    }
}

fn python_json(value: &Value) -> Option<String> {
    dumps(&Json::from(value), PYTHON).ok()
}
