//! The model's validators (`workflows/agent_models.py`, `workflows/definitions.py`).
//!
//! Each returns the message pydantic reports after its `Value error, ` prefix.

use serde_json::{Map, Value};

use super::python;

/// A model's `mode="before"` validators.
#[derive(Clone, Copy)]
pub(super) enum ModelPre {
    /// `reject_legacy_step_keys` then `normalize_empty_strings` (agent_models.py:159-170,318-353).
    AgentBody,
}

/// A field's `mode="before"` validator.
#[derive(Clone, Copy)]
pub(super) enum Coerce {
    Surfaces,
    ReasoningEffort,
}

/// A field's `mode="after"` validator.
#[derive(Clone, Copy)]
pub(super) enum FieldCheck {
    NonBlankPrompt,
    CapabilitiesWildcard,
    SpawnWildcard,
    Routing(&'static [&'static str]),
    /// `WorkflowStep.validate_message_protocols` (definitions.py:775-781), run by the engine.
    MessageProtocols,
}

/// A model's `mode="after"` validators, run only when every field validated.
#[derive(Clone, Copy)]
pub(super) enum ModelCheck {
    IdleTtl,
    SurfacePrompts,
    Protocol,
}

const ALL_CAPABILITIES: &str = gobby_core::capabilities::ALL_CAPABILITIES;
const SPAWN_ANY_AGENT: &str = "*";

/// `DEVELOPMENT_FORWARD_LEAF_CATEGORIES` (tasks/categories.py).
pub(super) const TASK_CATEGORIES: &[&str] = &["code", "config", "docs", "refactor", "test"];
/// `IMPLEMENTATION_DOMAINS` (tasks/categories.py).
pub(super) const IMPLEMENTATION_DOMAINS: &[&str] = &["backend", "frontend", "fullstack"];

pub(super) fn pre(pre: ModelPre, data: &mut Map<String, Value>) -> Result<(), String> {
    match pre {
        ModelPre::AgentBody => {
            reject_legacy_keys(data)?;
            replace_empty_strings(data);
            Ok(())
        }
    }
}

/// `normalize_empty_strings` (agent_models.py:159-170).
pub(super) fn replace_empty_strings(data: &mut Map<String, Value>) {
    for field in ["checkout_mode", "provider"] {
        if let Some(value) = data.get_mut(field)
            && value.as_str() == Some("")
        {
            *value = Value::from("inherit");
        }
    }
    if let Some(value) = data.get_mut("surfaces")
        && value.as_str() == Some("")
    {
        *value = Value::from(vec!["spawn"]);
    }
}

fn reject_legacy_keys(data: &Map<String, Value>) -> Result<(), String> {
    if data.contains_key("isolation") {
        return Err("top-level isolation is no longer accepted: use checkout_mode".to_owned());
    }
    let replaced: Vec<String> = [
        ("steps", "step_workflow.steps"),
        ("step_variables", "step_workflow.variables"),
        ("exit_condition", "step_workflow.exit_condition"),
    ]
    .iter()
    .filter(|(key, _)| data.contains_key(*key))
    .map(|(key, replacement)| format!("{key} (use {replacement})"))
    .collect();
    if !replaced.is_empty() {
        return Err(format!(
            "top-level step fields are no longer accepted: {}",
            replaced.join(", ")
        ));
    }
    if data.contains_key("skills") {
        return Err("top-level skills map is no longer accepted: use \
                    workflows.skill_selectors for discovery and \
                    step_workflow.variables.required_skills for required loads"
            .to_owned());
    }
    let prompts: Vec<&str> = ["role", "goal", "personality", "instructions"]
        .into_iter()
        .filter(|key| data.contains_key(*key))
        .collect();
    if !prompts.is_empty() {
        return Err(format!(
            "legacy prompt fields are no longer accepted: {}; move interactive guidance to \
             prompts.persona and spawned-run instructions to prompts.agent",
            prompts.join(", ")
        ));
    }
    Ok(())
}

pub(super) fn coerce(coerce: Coerce, value: Value) -> Result<Value, String> {
    match coerce {
        // agent_models.py:383-398
        Coerce::Surfaces => match value {
            Value::Null => Ok(Value::from(vec!["spawn"])),
            Value::String(text) if text.is_empty() => Ok(Value::from(vec!["spawn"])),
            Value::String(text) => Ok(Value::Array(vec![Value::String(text)])),
            Value::Array(items) => {
                let mut unique: Vec<Value> = Vec::with_capacity(items.len());
                for item in items {
                    if !item.is_string() {
                        return Err("surfaces entries must be strings".to_owned());
                    }
                    if !unique.contains(&item) {
                        unique.push(item);
                    }
                }
                Ok(Value::Array(unique))
            }
            _ => Err("surfaces must be a string or list of strings".to_owned()),
        },
        // agent_models.py:374-381 with agents/reasoning.py:45-52
        Coerce::ReasoningEffort => match value {
            Value::Null => Ok(Value::Null),
            Value::String(text) => {
                let normalized = python::strip(&text).to_lowercase();
                Ok(if normalized.is_empty() {
                    Value::Null
                } else {
                    Value::String(normalized)
                })
            }
            _ => Err("reasoning_effort must be a string".to_owned()),
        },
    }
}

pub(super) fn field_check(check: FieldCheck, field: &str, value: Value) -> Result<Value, String> {
    match check {
        // agent_models.py:108-115
        FieldCheck::NonBlankPrompt => match value.as_str() {
            Some(text) if python::strip(text).is_empty() => {
                Err("prompt blocks must be non-empty strings".to_owned())
            }
            _ => Ok(value),
        },
        // agent_models.py:400-408
        FieldCheck::CapabilitiesWildcard => exclusive(value, ALL_CAPABILITIES, |wildcard| {
            format!(
                "capabilities is [{wildcard}] for every permission capability, \
                 or a list of capability names, never both"
            )
        }),
        // agent_models.py:410-418
        FieldCheck::SpawnWildcard => exclusive(value, SPAWN_ANY_AGENT, |wildcard| {
            format!(
                "spawnable_agents is [{wildcard}] for any agent, \
                 or a list of agent names, never both"
            )
        }),
        // agent_models.py:451-462
        FieldCheck::Routing(allowed) => {
            let items = strings(&value);
            let mut unknown: Vec<&str> = items
                .iter()
                .copied()
                .filter(|item| !allowed.contains(item))
                .collect();
            if !unknown.is_empty() {
                unknown.sort_unstable();
                unknown.dedup();
                return Err(format!(
                    "Unsupported {field}: {}",
                    python::repr_list(&unknown)
                ));
            }
            let mut unique: Vec<&str> = Vec::with_capacity(items.len());
            for item in items {
                if !unique.contains(&item) {
                    unique.push(item);
                }
            }
            Ok(Value::from(unique))
        }
        FieldCheck::MessageProtocols => Ok(value),
    }
}

fn exclusive(
    value: Value,
    wildcard: &str,
    message: impl Fn(&str) -> String,
) -> Result<Value, String> {
    let items = strings(&value);
    if items.contains(&wildcard) && items != [wildcard] {
        return Err(message(&python::repr(wildcard)));
    }
    Ok(value)
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

pub(super) fn model_check(check: ModelCheck, model: &Map<String, Value>) -> Result<(), String> {
    match check {
        // agent_models.py:355-359
        ModelCheck::IdleTtl => {
            let ttl = model
                .get("idle_ttl_seconds")
                .is_some_and(|ttl| !ttl.is_null());
            if ttl && model.get("execution_mode").and_then(Value::as_str) != Some("interactive") {
                return Err("idle_ttl_seconds requires interactive execution_mode".to_owned());
            }
            Ok(())
        }
        // agent_models.py:361-372
        ModelCheck::SurfacePrompts => {
            let surfaces = model.get("surfaces").map(strings).unwrap_or_default();
            for surface in ["persona", "spawn"] {
                let block = if surface == "spawn" { "agent" } else { surface };
                let missing = model
                    .get("prompts")
                    .and_then(|prompts| prompts.get(block))
                    .is_none_or(Value::is_null);
                if surfaces.contains(&surface) && missing {
                    return Err(format!(
                        "surfaces includes '{surface}', so prompts.{block} must be a non-empty \
                         string"
                    ));
                }
            }
            Ok(())
        }
        ModelCheck::Protocol => protocol(model),
    }
}

/// `SeatMessageProtocol.validate_protocol` (definitions.py:714-739).
///
/// D18 known-bad rows (coordinator ruling, Dec 2): the pattern compiles with fancy-regex
/// 0.11, so its error text follows the prefix in place of `re.error`'s, and Python-only
/// syntax such as the `\Z` anchor is refused.
fn protocol(model: &Map<String, Value>) -> Result<(), String> {
    let text = |key: &str| model.get(key).and_then(Value::as_str);
    let truthy = |key: &str| text(key).is_some_and(|value| !value.is_empty());
    let set = |key: &str| model.get(key).is_some_and(|value| !value.is_null());

    let reporting = set("report_prefixes") || set("report_step");
    if reporting {
        let prefixes = model
            .get("report_prefixes")
            .map(strings)
            .unwrap_or_default();
        if prefixes.is_empty()
            || prefixes.iter().any(|prefix| prefix.is_empty())
            || !truthy("report_step")
        {
            return Err("Reporting requires nonempty report_prefixes and report_step".to_owned());
        }
    }
    let consensus = [
        "consensus_pattern",
        "consensus_step",
        "withdrawal_step",
        "consensus_event",
        "withdrawal_event",
    ];
    if consensus.iter().any(|key| set(key)) {
        if !consensus.iter().all(|key| truthy(key)) {
            return Err("Consensus requires a pattern, steps and event identifiers".to_owned());
        }
        let pattern = fancy_regex::Regex::new(text("consensus_pattern").unwrap_or_default())
            .map_err(|error| format!("Invalid consensus_pattern: {error}"))?;
        if pattern.captures_len().saturating_sub(1) < 2 {
            return Err("consensus_pattern must capture an event and a commit SHA".to_owned());
        }
    } else if !reporting {
        return Err("A message protocol must declare reporting or consensus behavior".to_owned());
    }
    Ok(())
}
