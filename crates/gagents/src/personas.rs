//! Pure variable changes for a live persona switch.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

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
