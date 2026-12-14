//! Pure variable changes for a live persona switch.

use std::collections::BTreeSet;

use gobby_workflows::matching::selectors::{
    MalformedSkillMetadata, SkillFacts, resolve_skills_for_agent,
};
use serde_json::{Map, Value, json};

/// Persona variables and the skill selection that produced them.
pub type PersonaDefinitionChanges = (Map<String, Value>, Option<BTreeSet<String>>);

/// Compute persona changes from a normalized definition and the available skills.
pub fn persona_definition_changes(
    body: &Value,
    skills: &[SkillFacts<'_>],
) -> Result<PersonaDefinitionChanges, MalformedSkillMetadata> {
    let active_skills = resolve_skills_for_agent(body, skills)?;
    let changes = persona_changes(
        body["name"].as_str().unwrap_or_default(),
        active_skills.as_ref(),
        body["workflows"]["skill_format"].as_str(),
    );
    Ok((changes, active_skills))
}

/// Return the prompt identity, selected skill settings, and reinjection markers.
pub fn persona_changes(
    name: &str,
    active_skills: Option<&BTreeSet<String>>,
    skill_format: Option<&str>,
) -> Map<String, Value> {
    Map::from_iter([
        ("_persona_name".into(), json!(name)),
        ("_active_skill_names".into(), json!(active_skills)),
        ("_skill_format".into(), json!(skill_format)),
        ("_agent_context_injected".into(), Value::Bool(false)),
        ("_agent_identity_reinject".into(), Value::Bool(true)),
    ])
}
