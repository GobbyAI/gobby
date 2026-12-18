//! Python's `project_verification/synthesis.py`: the request sent to the text-generation
//! service and the validation of its reply as data against deterministic evidence.
//!
//! The reply is never executed: an entry is accepted only as an exact evidenced candidate.

use std::path::Path;

use gobby_ai::llm::TextGenerationRequest;
use serde_json::{Map, Value, json};

use super::candidates::{SLOTS, VerificationCandidate, safe};
use super::report::{python_float, python_json, python_str};

const CALLER: &str = "project_verification.refresh";
const SYSTEM_PROMPT: &str = "You select project verification commands from evidenced candidates.\nReturn only JSON. Do not invent commands. Prefer commands supported by CI,\nmanifests, package scripts, Make/Just/Task recipes, validation docs, or existing\n.gobby/project.json entries. Reject mutating validation forms such as formatters\nwithout --check or commands with --fix.";

/// The accepted candidates, in reply order, and each refused entry as
/// `{name, command, reason}`.
pub(super) struct Review<'a> {
    pub(super) accepted: Vec<&'a VerificationCandidate>,
    pub(super) rejected: Vec<Value>,
}

/// `validate_synthesis`: the first failing check names each refused entry.
pub(super) fn review<'a>(
    candidates: &'a [VerificationCandidate],
    response: &Value,
    threshold: f64,
) -> Review<'a> {
    let mut review = Review {
        accepted: Vec::new(),
        rejected: Vec::new(),
    };
    for (name, entry) in entries(response) {
        let mut reject = |command: &str, reason: &str| {
            review
                .rejected
                .push(json!({"name": name, "command": command, "reason": reason}));
        };
        let command = match entry.get("command") {
            Some(Value::String(command)) if !command.trim().is_empty() => command.as_str(),
            command => {
                reject(
                    &python_str(command.unwrap_or(&Value::Null)),
                    "missing command",
                );
                continue;
            }
        };
        let confidence = match entry.get("confidence") {
            Some(Value::Number(number)) => number.as_f64(),
            // Python's `bool` is an `int`.
            Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
            _ => None,
        };
        let Some(confidence) = confidence else {
            reject(command, "missing numeric confidence");
            continue;
        };
        if confidence < threshold {
            reject(command, "below confidence threshold");
            continue;
        }
        if !SLOTS.contains(&name.as_str()) && !candidates.iter().any(|c| c.name == name) {
            reject(command, "unsupported command name");
            continue;
        }
        if !safe(command, None) {
            reject(command, "mutating validation command");
            continue;
        }
        // The last candidate with the same name and whitespace-normalized command wins.
        let Some(candidate) = candidates.iter().rev().find(|candidate| {
            candidate.name == name
                && candidate
                    .command
                    .split_whitespace()
                    .eq(command.split_whitespace())
        }) else {
            reject(command, "command lacks deterministic evidence");
            continue;
        };
        review.accepted.push(candidate);
    }
    review
}

/// `_iter_command_entries`: `commands` then `custom`, each an object entry; a string is a
/// command with confidence zero, and any other value its `str()`.
fn entries(response: &Value) -> Vec<(String, Map<String, Value>)> {
    ["commands", "custom"]
        .into_iter()
        .flat_map(|key| response[key].as_object().into_iter().flatten())
        .map(|(name, entry)| {
            let entry = match entry {
                Value::Object(entry) => entry.clone(),
                entry => Map::from_iter([
                    ("command".to_owned(), json!(python_str(entry))),
                    ("confidence".to_owned(), json!(0.0)),
                ]),
            };
            (name.clone(), entry)
        })
        .collect()
}

/// `_build_prompt`.
fn prompt(evidence: &Value, candidates: &[VerificationCandidate], threshold: f64) -> String {
    python_json(&json!({
        "task": "Select verification commands for .gobby/project.json.",
        "schema": {
            "commands": {
                "<name>": {
                    "command": "<exact candidate command>",
                    "confidence": "number between 0 and 1",
                    "sources": ["evidence source names"],
                    "rationale": "brief reason",
                },
            },
        },
        "rules": [
            "Use only exact commands from candidates.",
            format!("Use confidence >= {}.", python_float(threshold)),
            "Use standard names when applicable; keep frontend/manual entries as custom names.",
            "Do not return mutating commands such as --fix or formatter writes.",
        ],
        "evidence": evidence,
        "candidates": candidates.iter().map(VerificationCandidate::to_prompt).collect::<Vec<_>>(),
    }))
}

/// `synthesize_verification_commands`'s request. The service's request carries no JSON
/// schema; the prompt states the shape.
pub(super) fn request(
    root: &Path,
    evidence: &Value,
    candidates: &[VerificationCandidate],
    profile: &str,
    models: &[String],
    threshold: f64,
) -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: prompt(evidence, candidates, threshold),
        profile: Some(profile.to_owned()),
        candidates: models.iter().map(|model| json!(model)).collect(),
        system_prompt: Some(SYSTEM_PROMPT.to_owned()),
        caller: Some(CALLER.to_owned()),
        cwd: Some(root.to_string_lossy().into_owned()),
        ..TextGenerationRequest::default()
    }
}
