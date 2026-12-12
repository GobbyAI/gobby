//! Pure definition resolution and the variable changes requested by activation.

use std::collections::BTreeSet;
use std::{error::Error, fmt};

use gobby_workflows::matching::selectors::{MalformedSkillMetadata, RuleFacts, SkillFacts};
use serde_json::{Map, Value};

/// Resolve the normalized definition for the caller's session source.
pub fn resolved_body(body: &Value, _cli_source: Option<&str>) -> Value {
    body.clone()
}

/// Hash the resolved definition body used by activation.
pub fn definition_pin(_body: &Value) -> Result<String, serde_json::Error> {
    Ok(String::new())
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
    _inputs: &DefinitionInputs<'_>,
) -> Result<DefinitionChanges, DefinitionChangesError> {
    Ok(DefinitionChanges {
        changes: Map::new(),
        active_rules: BTreeSet::new(),
        active_skills: None,
    })
}
