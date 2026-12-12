//! MCP call tracking (workflows/observer_mcp.py:21-48, 266-386).

use serde_json::{Map, Value};

use super::ObserverResult;
use super::mcp_skills::{track_batch_completed, track_loaded_skill, track_unresolvable_extra};
use super::values::Scratch;
use crate::event::{HookEvent, HookEventType};
use crate::normalize::segments::truthy;

// observer_mcp.py:14-18.
const MAX_MCP_RESULT_ENTRIES: usize = 64;
const MAX_MCP_RESULT_FIELDS: usize = 16;
const MAX_MCP_RESULT_NAME_LENGTH: usize = 128;
const MAX_MCP_RESULT_STRING_LENGTH: usize = 256;
const MCP_FAILURE_FIELDS: [&str; 3] = ["success", "error", "status"];

pub(super) fn observe(event: &HookEvent, variables: &Map<String, Value>) -> ObserverResult {
    if event.event_type != HookEventType::AfterTool || event.data.is_empty() {
        return ObserverResult::Unchanged;
    }
    let data = &event.data;
    let (server, tool) = match (data.get("mcp_server"), data.get("mcp_tool")) {
        (Some(server), Some(tool)) if truthy(server) && truthy(tool) => (server, tool),
        _ => return ObserverResult::Unchanged,
    };
    // A truthy non-string name raises in Python (`len()` or hashing, :301-313): an observer
    // failure.
    let (Some(server), Some(tool)) = (server.as_str(), tool.as_str()) else {
        return ObserverResult::Failed;
    };
    let empty = Value::Object(Map::new());
    let tool_output = data
        .get("tool_output")
        .filter(|output| truthy(output))
        .unwrap_or(&empty);

    let mut scratch = Scratch::new(variables);
    let tracked = track_mcp_call(&mut scratch, server, tool, tool_output);
    if server == "gobby-skills" && matches!(tool, "get_skill" | "get_skill_file") {
        let reference = tool == "get_skill_file";
        if tracked {
            track_loaded_skill(&mut scratch, tool_output, reference);
            if !reference {
                track_batch_completed(&mut scratch, tool_output);
            }
        } else {
            let tool_input = data
                .get("tool_input")
                .filter(|input| truthy(input))
                .unwrap_or(&empty);
            track_unresolvable_extra(&mut scratch, tool_input, tool_output, reference);
        }
    }
    scratch.finish()
}

fn is_false(map: &Map<String, Value>, key: &str) -> bool {
    matches!(map.get(key), Some(Value::Bool(false)))
}

/// `_track_mcp_call` (:266-339). Python mutates a held `mcp_calls` or `mcp_results` mapping in
/// place; each such mutation is written here as an assignment of the whole mapping.
fn track_mcp_call(scratch: &mut Scratch<'_>, server: &str, tool: &str, output: &Value) -> bool {
    let mut result: Option<&Value> = None;
    if let Some(output) = output.as_object() {
        if output.get("error").is_some_and(truthy)
            || output.get("status").and_then(Value::as_str) == Some("error")
            || is_false(output, "success")
        {
            return false;
        }
        result = output.get("result");
        if let Some(inner) = result.and_then(Value::as_object)
            && (inner.get("error").is_some_and(truthy) || is_false(inner, "success"))
        {
            return false;
        }
    }

    let held_calls = scratch.get("mcp_calls").and_then(Value::as_object).cloned();
    let calls_created = held_calls.is_none();
    let mut calls = held_calls.unwrap_or_default();
    let held_server = calls.get(server).and_then(Value::as_array).cloned();
    let server_created = held_server.is_none();
    let mut server_calls = held_server.unwrap_or_default();
    let tool_value = Value::String(tool.to_owned());
    let appended = !server_calls.contains(&tool_value);
    if appended {
        server_calls.push(tool_value);
    }
    if calls_created || server_created || appended {
        calls.insert(server.to_owned(), Value::Array(server_calls));
        scratch.set("mcp_calls", calls);
    }

    if server.chars().count() > MAX_MCP_RESULT_NAME_LENGTH
        || tool.chars().count() > MAX_MCP_RESULT_NAME_LENGTH
    {
        return true;
    }

    let mut results = scratch
        .get("mcp_results")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut server_results = results
        .get(server)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    server_results.insert(tool.to_owned(), summarize_mcp_result(result));
    results.insert(server.to_owned(), Value::Object(server_results));
    trim_mcp_results(&mut results);
    scratch.set("mcp_results", results);
    true
}

/// `_summarize_mcp_result` (:342-366): bounded top-level scalars, failure fields first. A
/// nested list or mapping is dropped.
fn summarize_mcp_result(result: Option<&Value>) -> Value {
    let result = match result {
        None | Some(Value::Null) => return Value::Null,
        Some(Value::Object(result)) => result,
        Some(_) => return Value::Object(Map::new()),
    };
    let ordered = MCP_FAILURE_FIELDS
        .iter()
        .copied()
        .filter(|field| result.contains_key(*field))
        .chain(
            result
                .keys()
                .map(String::as_str)
                .filter(|key| !MCP_FAILURE_FIELDS.contains(key)),
        );
    let mut summary = Map::new();
    for field in ordered {
        if summary.len() >= MAX_MCP_RESULT_FIELDS {
            break;
        }
        if field.chars().count() > MAX_MCP_RESULT_NAME_LENGTH {
            continue;
        }
        let Some(value) = result.get(field) else {
            continue;
        };
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => {
                summary.insert(field.to_owned(), value.clone());
            }
            Value::String(text) if text.chars().count() <= MAX_MCP_RESULT_STRING_LENGTH => {
                summary.insert(field.to_owned(), value.clone());
            }
            _ if field == "error" && truthy(value) => {
                summary.insert(field.to_owned(), Value::Bool(true));
            }
            _ => {}
        }
    }
    Value::Object(summary)
}

/// `_trim_mcp_results` (:369-386): evict the oldest summaries until at most 64 remain. With
/// `preserve_order` (enabled in this crate's manifest), `shift_remove` keeps the insertion
/// order Python's dicts keep.
fn trim_mcp_results(results: &mut Map<String, Value>) {
    let total: usize = results
        .values()
        .filter_map(Value::as_object)
        .map(Map::len)
        .sum();
    let Some(mut excess) = total
        .checked_sub(MAX_MCP_RESULT_ENTRIES)
        .filter(|excess| *excess > 0)
    else {
        return;
    };
    let servers: Vec<String> = results.keys().cloned().collect();
    for server in servers {
        let Some(Value::Object(server_results)) = results.get_mut(&server) else {
            continue;
        };
        while excess > 0 {
            let Some(oldest) = server_results.keys().next().cloned() else {
                break;
            };
            server_results.shift_remove(&oldest);
            excess -= 1;
        }
        if server_results.is_empty() {
            results.shift_remove(&server);
        }
        if excess == 0 {
            return;
        }
    }
}
