//! Pure definition resolution and the variable changes requested by activation.

use std::collections::BTreeSet;
use std::{error::Error, fmt};

use gobby_templates::rule_digest::compute_definition_hash;
use gobby_workflows::matching::selectors::{
    MalformedSkillMetadata, RuleFacts, SkillFacts, resolve_rules_for_agent,
    resolve_skills_for_agent, resolve_variables_for_agent,
};
use serde_json::{Map, Value, json};

/// Resolve the normalized definition for the caller's session source.
pub fn resolved_body(body: &Value, cli_source: Option<&str>) -> Value {
    let mut resolved = body.clone();
    if resolved["provider"] == "inherit" {
        let source = cli_source
            .filter(|source| !source.is_empty())
            .unwrap_or("claude");
        resolved["provider"] = json!(source);
    }
    resolved
}

/// Hash the resolved definition body used by activation.
pub fn definition_pin(body: &Value) -> Result<String, serde_json::Error> {
    compute_definition_hash(&serde_json::to_string(body)?)
}

/// The resolved definition and already loaded rows used to compute its changes.
pub struct DefinitionInputs<'a> {
    pub body: &'a Value,
    pub rules: &'a [RuleFacts<'a>],
    pub skills: &'a [SkillFacts<'a>],
    pub variables: &'a [RuleFacts<'a>],
    pub defaults: &'a Map<String, Value>,
    pub spawned: bool,
}

/// Requested variable changes and resolved rule and skill selections.
#[derive(Debug, PartialEq, Eq)]
pub struct DefinitionChanges {
    pub definition_hash: String,
    pub changes: Map<String, Value>,
    pub active_rules: BTreeSet<String>,
    pub active_skills: Option<BTreeSet<String>>,
}

#[derive(Debug)]
pub enum DefinitionChangesError {
    SkillMetadata(MalformedSkillMetadata),
    Pin(serde_json::Error),
}

impl fmt::Display for DefinitionChangesError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SkillMetadata(error) => fmt::Display::fmt(error, formatter),
            Self::Pin(_) => formatter.write_str("Could not hash the agent definition"),
        }
    }
}

impl Error for DefinitionChangesError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SkillMetadata(error) => Some(error),
            Self::Pin(error) => Some(error),
        }
    }
}

/// Compute the changes activation would request without writing them.
pub fn build_definition_changes(
    inputs: &DefinitionInputs<'_>,
) -> Result<DefinitionChanges, DefinitionChangesError> {
    let body = inputs.body;
    let workflows = &body["workflows"];
    let active_rules = resolve_rules_for_agent(body, inputs.rules);
    let active_skills = resolve_skills_for_agent(body, inputs.skills)
        .map_err(DefinitionChangesError::SkillMetadata)?;
    let mut changes = Map::from_iter([
        ("_agent_type".into(), body["name"].clone()),
        ("_active_rule_names".into(), json!(active_rules)),
        ("is_spawned_agent".into(), Value::Bool(inputs.spawned)),
        ("_active_skill_names".into(), json!(active_skills)),
        ("_skill_format".into(), workflows["skill_format"].clone()),
    ]);

    let mut keys = BTreeSet::new();
    if let Some(variables) = workflows["variables"].as_object() {
        for (name, value) in variables {
            if name.starts_with('_')
                && !matches!(name.as_str(), "_seat_procedure" | "_seat_references")
            {
                continue;
            }
            changes.insert(name.clone(), value.clone());
            keys.insert(name.clone());
        }
    }
    changes.insert("_agent_definition_explicit_keys".into(), json!(keys));

    let active_variables = resolve_variables_for_agent(body, inputs.variables);
    for (name, value) in inputs.defaults {
        if !changes.contains_key(name)
            && active_variables
                .as_ref()
                .is_none_or(|active| active.contains(name))
        {
            changes.insert(name.clone(), value.clone());
            keys.insert(name.clone());
        }
    }
    for (field, key) in [
        ("blocked_tools", "_agent_blocked_tools"),
        ("blocked_mcp_tools", "_agent_blocked_mcp_tools"),
    ] {
        let blocked = body[field].as_array().cloned().unwrap_or_default();
        changes.insert(key.into(), Value::Array(blocked));
    }
    if body["step_workflow"]["steps"]
        .as_array()
        .is_some_and(|steps| !steps.is_empty())
    {
        changes.insert("step_workflow_complete".into(), Value::Bool(false));
        keys.insert("step_workflow_complete".into());
    }
    let pin = definition_pin(body).map_err(DefinitionChangesError::Pin)?;
    changes.insert("_agent_definition_hash".into(), Value::String(pin.clone()));
    changes.insert("_agent_definition_keys".into(), json!(keys));

    Ok(DefinitionChanges {
        definition_hash: pin,
        changes,
        active_rules,
        active_skills,
    })
}
