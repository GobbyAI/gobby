//! Python-compatible rule digest and unresolved template substitutions.

pub fn canonical_rule_json(input: &str) -> Result<String, serde_json::Error> {
    Ok(input.to_owned())
}

pub fn compute_definition_hash(_input: &str) -> Result<String, serde_json::Error> {
    Ok(String::new())
}

pub fn resolve_sync_placeholders(input: &str) -> Result<String, serde_json::Error> {
    Ok(input.to_owned())
}
