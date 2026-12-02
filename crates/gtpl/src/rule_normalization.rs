//! Bundled rule authoring and stored definition normalization.

use serde_json::{Map, Number, Value};

use crate::agent_model::python::{lax_bool, lax_int};

#[derive(Debug, PartialEq)]
pub struct NormalizedRule {
    pub body: Map<String, Value>,
    pub metadata: Map<String, Value>,
}

pub fn normalize_rule_yaml_entry(
    rule: &Map<String, Value>,
    defaults: &Map<String, Value>,
) -> Result<NormalizedRule, String> {
    let mut body = rule.clone();
    for key in ["group", "audience", "tags", "sources"] {
        if let Some(value) = defaults.get(key) {
            body.entry(key).or_insert_with(|| value.clone());
        }
    }
    body.shift_remove("override");
    if let Some(sources) = body.shift_remove("sources")
        && !sources.is_null()
        && !strings(&sources)
    {
        return Err("sources must be a list of strings".to_owned());
    }
    if let Some(effect) = body.shift_remove("effect") {
        if body.contains_key("effects") {
            return Err("Declare either effect or effects".to_owned());
        }
        body.insert("effects".to_owned(), Value::Array(vec![effect]));
    }
    let mut metadata = Map::new();
    let mut errors = Vec::new();
    for key in ["name", "description", "enabled", "priority", "tags"] {
        if let Some(value) = body.shift_remove(key) {
            match normalize_metadata(key, value) {
                Ok(value) if key != "name" || !value.is_null() => {
                    metadata.insert(key.to_owned(), value);
                }
                Ok(_) => {}
                Err(reason) => errors.push(format!("{key}: {reason}")),
            }
        }
    }
    if !errors.is_empty() {
        return Err(format!("Invalid rule definition: {}", errors.join("\n")));
    }
    Ok(NormalizedRule { body, metadata })
}

fn normalize_metadata(key: &str, value: Value) -> Result<Value, String> {
    match key {
        "description" if !value.is_string() && !value.is_null() => {
            Err("Input should be a valid string".to_owned())
        }
        "enabled" => lax_bool(&value).map(Value::from),
        "priority" => {
            let priority = lax_int(&value)?;
            Number::from_i128(priority)
                .map(Value::Number)
                .ok_or_else(|| "integer out of range".to_owned())
        }
        "tags" if !strings(&value) => Err("tags must be a list of strings".to_owned()),
        _ => Ok(value),
    }
}

pub(crate) fn strings(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

pub fn prepare_rule_definition_for_persist(
    name: &str,
    mut body: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    crate::rule_disposition::apply(name, &mut body)
        .map_err(|errors| errors.into_iter().next().expect("at least one ambiguity"))?;
    Ok(body)
}
