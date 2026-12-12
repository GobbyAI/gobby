//! Pure variable changes for a live persona switch.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

pub fn persona_changes(
    _name: &str,
    _active_skills: Option<&BTreeSet<String>>,
    _skill_format: Option<&str>,
) -> Map<String, Value> {
    Map::new()
}
