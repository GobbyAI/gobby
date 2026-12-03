//! Agent definition files as JSON, read like `utils/strict_yaml.py`'s `load_strict_yaml`.
//!
//! Duplicate keys refuse the file. A merge key (`<<`) applies PyYAML's precedence: explicit
//! keys win, then earlier merge sources, and merged keys come first in the result.
//! Local `!` tags refuse the file. The reader drops certain unsupported non-local tags
//! and refuses or rounds integers outside `i64::MIN..=u64::MAX` (`debt:TPL` in
//! `docs/port/record.md`). Non-string or null keys and non-finite floats refuse it too,
//! since a stored body is JSON; Python accepts some of them (approved fail-closed D18 rows).
//!
//! D18 known-bad row (map-v2.md:2780): files are read as YAML 1.2, where PyYAML reads 1.1, so
//! `yes`/`no`/`on`/`off`, sexagesimal and dated scalars stay strings natively.

use serde_json::{Map, Number, Value};
use serde_yaml::Value as Yaml;

pub(crate) const NON_STRING_KEY: &str = "mapping keys must be strings";

pub(crate) fn is_duplicate_key_error(reason: &str) -> bool {
    // yaml_serde exposes the duplicate-key error through its Display text.
    reason.starts_with("duplicate entry ") || reason.contains(": duplicate entry ")
}

/// Native YAML errors that must prevent prompt publication and orphan cleanup.
pub(crate) fn frontmatter_refusal(reason: &str) -> Option<&str> {
    // yaml_serde displays the non-specific ! tag as !!. Named local tags
    // remain parse failures in PyYAML and keep the normal body fallback.
    if matches!(reason, "non-finite YAML number" | "unsupported YAML tag !!") {
        return Some(reason);
    }
    // yaml_serde only exposes these range and explicit scalar errors as text.
    // Remove the location suffix before matching the parser's expected type.
    let (message, _) = reason.rsplit_once(" at line ")?;
    if message.contains("invalid type: integer `")
        && [
            "` as u128, expected any YAML value",
            "` as i128, expected any YAML value",
        ]
        .into_iter()
        .any(|suffix| message.ends_with(suffix))
    {
        return Some("YAML integer outside native range");
    }
    let (invalid, expected) = message.rsplit_once(", expected ")?;
    if !invalid.contains("invalid value: string ") {
        return None;
    }
    match expected {
        "null" => Some("unsupported YAML null scalar"),
        "an integer" => Some("invalid YAML integer scalar"),
        "a float" => Some("invalid YAML float scalar"),
        "a boolean" => Some("invalid YAML boolean scalar"),
        _ => None,
    }
}

pub(crate) fn decode(text: &str) -> Result<Value, String> {
    let document: Yaml = serde_yaml::from_str(text).map_err(|error| error.to_string())?;
    json(document)
}

fn json(node: Yaml) -> Result<Value, String> {
    Ok(match node {
        Yaml::Null => Value::Null,
        Yaml::Bool(flag) => Value::Bool(flag),
        Yaml::Number(number) => number_json(&number)?,
        Yaml::String(text) => Value::String(text),
        Yaml::Sequence(items) => {
            Value::Array(items.into_iter().map(json).collect::<Result<_, _>>()?)
        }
        Yaml::Mapping(mapping) => Value::Object(mapping_json(mapping)?),
        Yaml::Tagged(tagged) => return Err(format!("unsupported YAML tag {}", tagged.tag)),
    })
}

fn number_json(number: &serde_yaml::Number) -> Result<Value, String> {
    if let Some(int) = number.as_i64() {
        return Ok(Value::from(int));
    }
    if let Some(int) = number.as_u64() {
        return Ok(Value::from(int));
    }
    number
        .as_f64()
        .and_then(Number::from_f64)
        .map(Value::Number)
        .ok_or_else(|| "non-finite YAML number".to_owned())
}

fn mapping_json(mapping: serde_yaml::Mapping) -> Result<Map<String, Value>, String> {
    let mut merged: Vec<(String, Value)> = Vec::new();
    let mut explicit: Vec<(String, Value)> = Vec::with_capacity(mapping.len());
    for (key, value) in mapping {
        match key {
            Yaml::String(key) if key == "<<" => merged.extend(merge_sources(value)?),
            Yaml::String(key) => explicit.push((key, json(value)?)),
            _ => return Err(NON_STRING_KEY.to_owned()),
        }
    }
    let mut out = Map::new();
    for (key, value) in merged.into_iter().chain(explicit) {
        out.insert(key, value);
    }
    Ok(out)
}

/// PyYAML `flatten_mapping`: a sequence of sources is applied last-to-first, so earlier
/// sources override later ones.
fn merge_sources(value: Yaml) -> Result<Vec<(String, Value)>, String> {
    let sources = match value {
        Yaml::Mapping(mapping) => vec![mapping],
        Yaml::Sequence(items) => items
            .into_iter()
            .rev()
            .map(|item| match item {
                Yaml::Mapping(mapping) => Ok(mapping),
                _ => Err("merge sources must be mappings".to_owned()),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err("merge sources must be mappings".to_owned()),
    };
    let mut pairs = Vec::new();
    for source in sources {
        pairs.extend(mapping_json(source)?);
    }
    Ok(pairs)
}

#[cfg(test)]
#[path = "yaml_tests.rs"]
mod tests;
