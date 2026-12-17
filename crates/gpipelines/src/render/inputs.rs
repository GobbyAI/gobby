//! Input-shape checks for pipelines that declare strict inputs.
//!
//! Mirrors `src/gobby/workflows/pipeline_inputs.py`.

use serde_json::{Map, Value};

/// Why `inputs` cannot launch `pipeline` (normalized definition JSON), or `None` when they can.
///
/// Mirrors `input_refusal` (`pipeline_inputs.py:11-30`): a strict pipeline refuses undeclared
/// keys, naming its sorted declared inputs and the sorted refused keys, then refuses the first
/// nested object or list given for a declared `type: string` input. A lenient pipeline accepts
/// any inputs.
pub fn input_refusal(pipeline: &Value, inputs: &Map<String, Value>) -> Option<String> {
    if pipeline.get("strict_inputs") != Some(&Value::Bool(true)) {
        return None;
    }
    let empty = Map::new();
    let declared = pipeline
        .get("inputs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let name = pipeline
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut unknown: Vec<&str> = inputs
        .keys()
        .filter(|key| !declared.contains_key(*key))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let mut names: Vec<&str> = declared.keys().map(String::as_str).collect();
        names.sort_unstable();
        return Some(format!(
            "pipeline '{name}' takes flat inputs {}; refused: {}",
            names.join(", "),
            unknown.join(", ")
        ));
    }
    inputs.iter().find_map(|(key, value)| {
        let is_string = declared
            .get(key)
            .and_then(|declared| declared.get("type"))
            .is_some_and(|kind| kind == "string");
        (is_string && (value.is_object() || value.is_array()))
            .then(|| format!("pipeline '{name}' input '{key}' takes a string, not a nested value"))
    })
}
