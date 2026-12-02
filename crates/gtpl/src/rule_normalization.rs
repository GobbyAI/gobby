//! Bundled rule authoring and stored definition normalization.

use serde_json::{Map, Value};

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
    for key in ["name", "description", "enabled", "priority", "tags"] {
        if let Some(value) = body.shift_remove(key) {
            let value = normalize_metadata(key, value)?;
            if key != "name" || !value.is_null() {
                metadata.insert(key.to_owned(), value);
            }
        }
    }
    Ok(NormalizedRule { body, metadata })
}

fn normalize_metadata(key: &str, value: Value) -> Result<Value, String> {
    let normalized = match key {
        "description" if !value.is_string() && !value.is_null() => None,
        "enabled" => as_bool(&value).map(Value::from),
        "priority" => as_priority(&value).map(Value::from),
        "tags" if !strings(&value) => None,
        _ => Some(value),
    };
    normalized.ok_or_else(|| format!("Invalid rule definition: invalid {key}"))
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

fn as_bool(value: &Value) -> Option<bool> {
    if let Some(value) = value.as_bool() {
        return Some(value);
    }
    if let Some(value) = value.as_str() {
        return match value.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        };
    }
    let number = value.as_f64()?;
    if number == 0.0 {
        Some(false)
    } else if number == 1.0 {
        Some(true)
    } else {
        None
    }
}

fn as_priority(value: &Value) -> Option<i32> {
    if let Some(value) = value.as_bool() {
        return Some(i32::from(value));
    }
    if let Some(value) = value.as_i64() {
        return i32::try_from(value).ok();
    }
    if let Some(value) = value.as_str()
        && let Ok(value) = value.trim().parse()
    {
        return Some(value);
    }
    let number = match value {
        Value::String(value) => value.trim().parse().ok()?,
        Value::Number(value) => value.as_f64()?,
        _ => return None,
    };
    (number.fract() == 0.0 && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&number))
        .then_some(number as i32)
}

pub fn prepare_rule_definition_for_persist(
    name: &str,
    mut body: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    crate::rule_disposition::apply(name, &mut body)
        .map_err(|errors| errors.into_iter().next().expect("at least one ambiguity"))?;
    Ok(body)
}
