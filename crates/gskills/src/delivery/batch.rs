//! Python's batch `get_skill(names=...)` (`get_skill.py:309-408`) and its exact
//! instruction identities (`skills/instruction_requirements.py:22-41`).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use serde_json::Value;

use super::cursor::{BatchCursor, batch_hash, decode_batch_cursor};
use super::page::build_batch_page;
use super::{
    Completion, DeliveryDocument, Tracker, error, fail, resolve_level, serve_scan_error, success,
};
use crate::scanner::Scanner;

/// Python `MAX_BATCH_NAMES`.
pub(super) const MAX_BATCH_NAMES: usize = 24;
const RESTART: &str = "Call get_skill again with names and without cursor to restart.";

/// One exact instruction identity: a skill, or one of its reference files.
pub(super) struct Requirement<'a> {
    pub(super) skill: &'a str,
    pub(super) path: Option<&'a str>,
}

/// Python `parse_instruction_requirement`. A skill name may be nested: each
/// `/`-separated segment matches Python's `NAME_PATTERN` (`validator.py:25`).
pub(super) fn parse_requirement(value: &str) -> Result<Requirement<'_>, String> {
    let (skill, path) = match value.split_once(':') {
        Some((skill, path)) => (skill, Some(path)),
        None => (value, None),
    };
    if !skill.split('/').all(name_segment) {
        return Err(format!(
            "Invalid skill name in instruction requirement: {}",
            py_repr(value)
        ));
    }
    let Some(path) = path else {
        return Ok(Requirement { skill, path: None });
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2
        || parts.first() != Some(&"references")
        || !path.ends_with(".md")
        || parts.iter().any(|part| matches!(*part, "" | "." | ".."))
        || path.chars().any(|character| "\\:%?#".contains(character))
        || path
            .chars()
            .any(|character| character.is_whitespace() || u32::from(character) < 32)
    {
        return Err(format!(
            "Invalid reference path in instruction requirement: {}",
            py_repr(value)
        ));
    }
    Ok(Requirement {
        skill,
        path: Some(path),
    })
}

/// `^[a-z][a-z0-9]*(-[a-z0-9]+)*$`.
fn name_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes.last() != Some(&b'-')
        && !segment.contains("--")
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Python `get_skill_batch`. `names`, `levels` and `cursor` are the request's
/// non-null values.
pub(super) fn deliver_batch(
    documents: &[DeliveryDocument],
    names: Option<&Value>,
    levels: Option<&Value>,
    cursor: Option<&str>,
    scanner: &mut Scanner,
    track: Tracker<'_>,
) -> Result<Value, Value> {
    let (names, levels, state) = match cursor {
        Some(cursor) => {
            if names.is_some() || levels.is_some() {
                return Err(error(
                    "invalid_cursor",
                    "Cursor continuation cannot include initial lookup arguments",
                    Some(RESTART),
                ));
            }
            let state = decode_batch_cursor(cursor).map_err(|failure| fail(failure, RESTART))?;
            (state.names.clone(), state.levels.clone(), Some(state))
        }
        None => {
            let names = string_list(names)?;
            if names.is_empty() {
                return Err(error(
                    "invalid_request",
                    "names must list at least one identity",
                    None,
                ));
            }
            if names.len() > MAX_BATCH_NAMES {
                return Err(error(
                    "invalid_request",
                    &format!("names lists more than {MAX_BATCH_NAMES}"),
                    None,
                ));
            }
            (names, string_map(levels)?, None)
        }
    };
    let stray: Vec<String> = levels
        .keys()
        .filter(|identity| !names.contains(*identity))
        .map(|identity| py_repr(identity))
        .collect();
    if !stray.is_empty() {
        return Err(error(
            "invalid_request",
            &format!(
                "levels names identities not requested: [{}]",
                stray.join(", ")
            ),
            None,
        ));
    }
    let Resolved {
        bodies,
        unavailable,
        effective_levels,
    } = resolve(documents, &names, &levels, scanner)?;
    let digest = batch_hash(&bodies);
    let state = match state {
        None => BatchCursor {
            names,
            levels,
            index: 0,
            offset: 0,
            content_hash: digest,
        },
        Some(state) if state.content_hash != digest => {
            return Err(error(
                "stale_cursor",
                "Instruction content changed after the cursor was issued",
                Some(RESTART),
            ));
        }
        Some(state) => state,
    };
    let result = build_batch_page(&bodies, &state, &unavailable)
        .map_err(|failure| fail(failure, RESTART))?;
    let completed: Vec<Completion<'_>> = result["page"]["completed"]
        .as_array()
        .map(|identities| {
            identities
                .iter()
                .filter_map(Value::as_str)
                .map(|identity| Completion {
                    identity,
                    level: effective_levels.get(identity).map(String::as_str),
                })
                .collect()
        })
        .unwrap_or_default();
    if !completed.is_empty() {
        track(&completed);
    }
    Ok(success(result))
}

struct Resolved {
    bodies: Vec<(String, String)>,
    unavailable: Vec<Value>,
    effective_levels: BTreeMap<String, String>,
}

/// Python `resolve_batch`: identities in first-seen order; unavailable ones
/// are reported, not served. An invalid level fails the whole call.
fn resolve(
    documents: &[DeliveryDocument],
    names: &[String],
    levels: &BTreeMap<String, String>,
    scanner: &mut Scanner,
) -> Result<Resolved, Value> {
    let mut seen = HashSet::new();
    let mut bodies = Vec::new();
    let mut unavailable = Vec::new();
    let mut effective_levels = BTreeMap::new();
    for identity in names {
        if !seen.insert(identity.as_str()) {
            continue;
        }
        let requirement = match parse_requirement(identity) {
            Ok(requirement) => requirement,
            Err(message) => {
                unavailable.push(unavailable_entry(identity, "invalid_identity", &message));
                continue;
            }
        };
        let (skill, content, level) = match requirement.path {
            None => {
                let Some(skill) = documents
                    .iter()
                    .find(|document| document.name == requirement.skill && document.path.is_none())
                else {
                    unavailable.push(unavailable_entry(identity, "not_found", "Skill not found"));
                    continue;
                };
                let level = resolve_level(skill, levels.get(identity).map(String::as_str))
                    .map_err(|message| {
                        error("invalid_level", &format!("{identity}: {message}"), None)
                    })?;
                let content = match &level {
                    Some(level) => format!("Active level: {level}\n\n{}", skill.content),
                    None => skill.content.clone(),
                };
                (skill, content, level)
            }
            Some(path) => {
                let Some(skill) = documents
                    .iter()
                    .find(|document| document.name == requirement.skill)
                else {
                    unavailable.push(unavailable_entry(identity, "not_found", "Skill not found"));
                    continue;
                };
                let Some(file) = documents.iter().find(|document| {
                    document.id == skill.id && document.path.as_deref() == Some(path)
                }) else {
                    unavailable.push(unavailable_entry(identity, "not_found", "File not found"));
                    continue;
                };
                let owner = documents
                    .iter()
                    .find(|document| document.id == skill.id && document.path.is_none())
                    .unwrap_or(skill);
                (owner, file.content.clone(), None)
            }
        };
        if let Some(message) = serve_scan_error(scanner, skill, requirement.path, &content) {
            unavailable.push(unavailable_entry(
                identity,
                "security_scan_failed",
                &message,
            ));
            continue;
        }
        if let Some(level) = level {
            effective_levels.insert(identity.clone(), level);
        }
        bodies.push((identity.clone(), marked_body(identity, &content)));
    }
    Ok(Resolved {
        bodies,
        unavailable,
        effective_levels,
    })
}

fn unavailable_entry(identity: &str, error_code: &str, message: &str) -> Value {
    serde_json::json!({"identity": identity, "error_code": error_code, "message": message})
}

/// Python `marked_body`: the body with its end marker on its own line.
fn marked_body(identity: &str, content: &str) -> String {
    let separator = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{content}{separator}<!-- end: {identity} -->\n")
}

fn string_list(value: Option<&Value>) -> Result<Vec<String>, Value> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| error("invalid_request", "names must be a list of strings", None)),
        Some(_) => Err(error(
            "invalid_request",
            "names must be a list of strings",
            None,
        )),
    }
}

fn string_map(value: Option<&Value>) -> Result<BTreeMap<String, String>, Value> {
    let invalid = || {
        error(
            "invalid_request",
            "levels must map identities to level names",
            None,
        )
    };
    match value {
        None => Ok(BTreeMap::new()),
        Some(Value::Object(levels)) => levels
            .iter()
            .map(|(identity, level)| {
                level
                    .as_str()
                    .map(|level| (identity.clone(), level.to_owned()))
            })
            .collect::<Option<BTreeMap<_, _>>>()
            .ok_or_else(invalid),
        Some(_) => Err(invalid()),
    }
}

/// Python `repr` of a string, as its messages quote one.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        let code = u32::from(character);
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if character == quote => {
                out.push('\\');
                out.push(character);
            }
            _ if code < 0x20 || (0x7f..=0x9f).contains(&code) => {
                // Writing into a String cannot fail.
                let _ = write!(out, "\\x{code:02x}");
            }
            _ => out.push(character),
        }
    }
    out.push(quote);
    out
}
