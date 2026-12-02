//! Bundled rule authoring and stored definition normalization.

use serde_json::{Map, Value};

#[derive(Debug, PartialEq)]
pub struct NormalizedRule {
    pub body: Map<String, Value>,
    pub metadata: Map<String, Value>,
}

pub fn normalize_rule_yaml_entry(
    _rule: &Map<String, Value>,
    _defaults: &Map<String, Value>,
) -> Result<NormalizedRule, String> {
    Ok(NormalizedRule {
        body: Map::new(),
        metadata: Map::new(),
    })
}

pub fn prepare_rule_definition_for_persist(
    _name: &str,
    body: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    Ok(body)
}
