//! The instruction-delivery ledgers the MCP observer keeps for the skills server's
//! `get_skill` and `get_skill_file` calls (workflows/observer_mcp.py:51-263).

use serde_json::{Map, Value};

use super::values::Scratch;
use crate::normalize::pyre::py_isspace;
use crate::normalize::segments::truthy;

const LOADED_SKILLS: &str = "loaded_skills";
const LOADED_REFERENCES: &str = "loaded_skill_references";

/// `parse_instruction_requirement(value).identity` (skills/instruction_requirements.py:22-41):
/// the identity, which equals `value` when valid, and whether it names a reference.
pub(crate) fn instruction_identity(value: &str) -> Option<(String, bool)> {
    let (skill, path) = match value.split_once(':') {
        Some((skill, path)) => (skill, Some(path)),
        None => (value, None),
    };
    if !valid_skill_name(skill) {
        return None;
    }
    let Some(path) = path else {
        return Some((skill.to_owned(), false));
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2
        || parts[0] != "references"
        || !path.ends_with(".md")
        || parts.iter().any(|part| matches!(*part, "" | "." | ".."))
        || path.contains(['\\', ':', '%', '?', '#'])
        || path.chars().any(|ch| py_isspace(ch) || (ch as u32) < 32)
    {
        return None;
    }
    Some((format!("{skill}:{path}"), true))
}

/// `NAME_PATTERN.fullmatch(name)` for `^[a-z][a-z0-9]*(-[a-z0-9]+)*$`
/// (skills/validator.py:25).
fn valid_skill_name(name: &str) -> bool {
    name.starts_with(|ch: char| ch.is_ascii_lowercase())
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

/// `candidate.get("result", candidate.get("structuredContent"))`.
fn unwrap_result(candidate: &Map<String, Value>) -> Option<&Value> {
    if candidate.contains_key("result") {
        candidate.get("result")
    } else {
        candidate.get("structuredContent")
    }
}

/// `_is_failed_result` (:140-146).
fn is_failed_result(candidate: &Map<String, Value>) -> bool {
    candidate.get("error").is_some_and(truthy)
        || candidate.get("status").and_then(Value::as_str) == Some("error")
        || matches!(candidate.get("success"), Some(Value::Bool(false)))
        || matches!(candidate.get("isError"), Some(Value::Bool(true)))
}

/// `_completed_instruction` (:149-168).
fn completed_instruction<'a>(output: &'a Value, field: &str) -> Option<&'a Map<String, Value>> {
    let mut candidate = output;
    for _ in 0..4 {
        let map = candidate.as_object()?;
        if is_failed_result(map) {
            return None;
        }
        if let Some(instruction) = map.get(field).and_then(Value::as_object) {
            let page = map.get("page")?.as_object()?;
            let complete = matches!(page.get("complete"), Some(Value::Bool(true)));
            let final_page = matches!(page.get("next_cursor"), None | Some(Value::Null));
            let has_content = instruction.get("content").is_some_and(Value::is_string);
            return (complete && final_page && has_content).then_some(instruction);
        }
        candidate = unwrap_result(map)?;
    }
    None
}

/// `_extract_loaded_skill_name` (:171-178) or `_extract_loaded_reference` (:181-193).
fn loaded_instruction(output: &Value, reference: bool) -> Option<String> {
    if !reference {
        let skill = completed_instruction(output, "skill")?;
        return skill
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
    }
    let file = completed_instruction(output, "file")?;
    let name = file.get("skill_name")?.as_str()?;
    let path = file.get("path")?.as_str()?;
    instruction_identity(&format!("{name}:{path}")).map(|(identity, _)| identity)
}

/// The held list under `key`, or a fresh one when it is not a list.
fn held_list(scratch: &Scratch<'_>, key: &str) -> Vec<Value> {
    scratch
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// `_append_unique` (:99-104): the list is assigned whether or not it grew.
fn append_unique(scratch: &mut Scratch<'_>, key: &str, value: &str) {
    let mut values = held_list(scratch, key);
    let value = Value::String(value.to_owned());
    if !values.contains(&value) {
        values.push(value);
    }
    scratch.set(key, values);
}

/// `_track_loaded_skill` (:51-74). `setdefault` and the final assignment write the ledger;
/// a held truthy non-list becomes a one-item list, a falsy one an empty list.
pub(super) fn track_loaded_skill(scratch: &mut Scratch<'_>, output: &Value, reference: bool) {
    let Some(name) = loaded_instruction(output, reference) else {
        return;
    };
    let key = if reference {
        LOADED_REFERENCES
    } else {
        LOADED_SKILLS
    };
    let mut loaded = match scratch.get(key) {
        Some(Value::Array(items)) => items.clone(),
        Some(held) if truthy(held) => vec![held.clone()],
        _ => Vec::new(),
    };
    let name = Value::String(name);
    if !loaded.contains(&name) {
        loaded.push(name);
    }
    scratch.set(key, loaded);
}

/// `_batch_page` (:107-118).
fn batch_page(output: &Value) -> Option<&Map<String, Value>> {
    let mut candidate = output;
    for _ in 0..4 {
        let map = candidate.as_object()?;
        if is_failed_result(map) {
            return None;
        }
        if map.get("instructions").is_some_and(Value::is_array)
            && map.get("page").is_some_and(Value::is_object)
        {
            return Some(map);
        }
        candidate = unwrap_result(map)?;
    }
    None
}

/// `_completed_batch_identities` (:121-137). A repeated identity keeps its last delivered
/// content, as the dict comprehension does.
fn completed_batch_identities(page: &Map<String, Value>) -> Vec<&str> {
    let Some(completed) = page
        .get("page")
        .and_then(Value::as_object)
        .and_then(|page| page.get("completed"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let instructions: Vec<&Map<String, Value>> = page
        .get("instructions")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    completed
        .iter()
        .filter_map(Value::as_str)
        .filter(|identity| {
            instructions
                .iter()
                .rev()
                .find(|item| item.get("identity").and_then(Value::as_str) == Some(*identity))
                .and_then(|item| item.get("content"))
                .and_then(Value::as_str)
                .is_some_and(|content| content.ends_with(&format!("<!-- end: {identity} -->\n")))
        })
        .collect()
}

/// `_track_batch_completed` (:77-96).
pub(super) fn track_batch_completed(scratch: &mut Scratch<'_>, output: &Value) {
    let Some(page) = batch_page(output) else {
        return;
    };
    for identity in completed_batch_identities(page) {
        let Some((identity, reference)) = instruction_identity(identity) else {
            continue;
        };
        let key = if reference {
            LOADED_REFERENCES
        } else {
            LOADED_SKILLS
        };
        append_unique(scratch, key, &identity);
    }
    let unavailable = page.get("unavailable").and_then(Value::as_array);
    for item in unavailable.into_iter().flatten() {
        if let Some(missing) = item
            .as_object()
            .and_then(|item| item.get("identity"))
            .and_then(Value::as_str)
            .filter(|missing| !missing.is_empty())
        {
            append_unique(scratch, "unavailable_instructions", missing);
        }
    }
}

/// `_requested_instruction` (:226-251).
fn requested_instruction(tool_input: &Value, reference: bool) -> Option<String> {
    let input = tool_input.as_object()?;
    let raw = if input.contains_key("arguments") {
        input.get("arguments")
    } else if input.contains_key("args") {
        input.get("args")
    } else {
        Some(tool_input)
    }?;
    let parsed;
    let arguments = match raw {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            parsed.as_object()?
        }
        other => other.as_object()?,
    };
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    if !reference {
        return Some(name.to_owned());
    }
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())?;
    instruction_identity(&format!("{name}:{path}")).map(|(identity, _)| identity)
}

/// `_is_not_found` (:254-263).
fn is_not_found(output: &Value) -> bool {
    let mut candidate = output;
    for _ in 0..3 {
        let Some(map) = candidate.as_object() else {
            return false;
        };
        if map.get("error_code").and_then(Value::as_str) == Some("not_found") {
            return true;
        }
        let Some(next) = unwrap_result(map) else {
            return false;
        };
        candidate = next;
    }
    false
}

/// `_track_unresolvable_claimed_task_extra_skill` (:196-223).
pub(super) fn track_unresolvable_extra(
    scratch: &mut Scratch<'_>,
    tool_input: &Value,
    output: &Value,
    reference: bool,
) {
    let Some(name) = requested_instruction(tool_input, reference) else {
        return;
    };
    let name = Value::String(name);
    // `variables.get("claimed_task_extra_skills") or []` must be a list holding the name.
    let listed = match scratch.get("claimed_task_extra_skills") {
        Some(Value::Array(extras)) => extras.contains(&name),
        _ => false,
    };
    if !listed || !is_not_found(output) {
        return;
    }
    let mut unresolvable = held_list(scratch, "unresolvable_claimed_task_extra_skills");
    if !unresolvable.contains(&name) {
        unresolvable.push(name);
    }
    scratch.set("unresolvable_claimed_task_extra_skills", unresolvable);
}
