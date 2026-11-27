//! The startup block check [`super::load_manifest`] applies, the same rule as the Python loader
//! (`tests/contracts/corpus_v3.py` `_check_startup_entry`).
//!
//! A startup config value is a scalar, or a list on a key the config registry types as a list
//! (`crates/gcore/assets/config/runtime_config_contract.json`, which the registry generates).
//! A list on a key whose items declare fields holds objects with only those fields, each of its
//! declared JSON type, and no string stands in for another type. A refusal returns the detail
//! Python prints after the manifest label, so both loaders refuse with the same text
//! (`tests/contracts/startup_config_vectors.json`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::{Map, Value};

/// The declared fields of each config key the registry types as a list of objects.
type ListFields = BTreeMap<String, Map<String, Value>>;

/// Checks the startup block of `manifest`, returning the refusal detail.
///
/// Group additions are checked first, under the label `<family>/<group>`, then each family's
/// startup entry, in the order the Python loader checks them.
pub(super) fn check_startup(manifest: &Value) -> Result<(), String> {
    if let Some(groups) = manifest.get("groups").and_then(Value::as_object) {
        for (family, declared) in groups {
            for (group, additions) in declared.as_object().into_iter().flatten() {
                check_entry_config(additions, &format!("{family}/{group}"))?;
            }
        }
    }
    for (family, entry) in manifest
        .get("startup")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        check_entry_config(entry, family)?;
    }
    Ok(())
}

/// Checks the config block of one startup entry.
fn check_entry_config(entry: &Value, family: &str) -> Result<(), String> {
    let Some(config) = entry.as_object().and_then(|entry| entry.get("config")) else {
        return Ok(());
    };
    let fields = registry_list_fields();
    let admitted = config.as_object().is_some_and(|config| {
        config
            .iter()
            .all(|(key, value)| is_config_value(fields, key, value))
    });
    if !admitted {
        return Err(format!(
            "startup '{family}' config maps keys to scalar values or lists of strings"
        ));
    }
    for (key, value) in config.as_object().into_iter().flatten() {
        let (Some(declared), Some(items)) = (fields.get(key), value.as_array()) else {
            continue;
        };
        if let Some(index) = items.iter().position(|item| !item_shaped(declared, item)) {
            return Err(format!(
                "startup '{family}' config '{key}' item {index} must be an object with the fields \
                 the config registry declares"
            ));
        }
    }
    Ok(())
}

/// A startup config value: a scalar, a list of strings, or a list on a fielded list key.
fn is_config_value(fields: &ListFields, key: &str, value: &Value) -> bool {
    match value {
        Value::Array(items) => fields.contains_key(key) || items.iter().all(Value::is_string),
        Value::String(_) | Value::Number(_) | Value::Bool(_) => true,
        Value::Null | Value::Object(_) => false,
    }
}

/// One list item: an object with only declared fields, every field without a default, and each
/// value of its declared JSON type.
fn item_shaped(declared: &Map<String, Value>, item: &Value) -> bool {
    let Some(item) = item.as_object() else {
        return false;
    };
    let required = declared
        .iter()
        .filter(|(_, spec)| spec.get("default").is_none())
        .all(|(name, _)| item.contains_key(name));
    required
        && item.iter().all(|(name, value)| {
            declared
                .get(name)
                .is_some_and(|spec| json_typed(value, &spec["type"]))
        })
}

/// Whether `value` has the declared JSON type (or one of a declared list), with no coercion.
fn json_typed(value: &Value, declared: &Value) -> bool {
    let names: Vec<&str> = match declared {
        Value::String(name) => vec![name.as_str()],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    names.into_iter().any(|name| match name {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => false,
    })
}

/// The registry's fielded list keys, read once from the generated config contract.
fn registry_list_fields() -> &'static ListFields {
    static FIELDS: OnceLock<ListFields> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../gcore/assets/config/runtime_config_contract.json");
        let text = std::fs::read(&path).expect("read the runtime config contract");
        let contract: Value = serde_json::from_slice(&text).expect("parse the config contract");
        contract["exactKeys"]
            .as_array()
            .expect("the config contract lists exactKeys")
            .iter()
            .filter(|row| row["type"] == "array")
            .filter_map(|row| {
                let key = row["key"].as_str()?;
                Some((key.to_owned(), row.get("fields")?.as_object()?.clone()))
            })
            .collect()
    })
}

#[cfg(test)]
#[path = "corpus_startup_tests.rs"]
mod tests;
