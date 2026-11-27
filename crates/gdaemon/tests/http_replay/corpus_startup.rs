//! The startup checks [`super::load_manifest`] applies, with the same rules and refusal text as
//! the Python loader (`tests/contracts/corpus_v3.py` `load_manifest`, `_check_startup` and
//! `_check_startup_entry`).
//!
//! Rust checks the manifest shape around each entry: `groups` maps declared families to objects
//! of named groups, `startup` appears only in schema 3 and is keyed by declared families, and
//! every group or startup entry is an object with only the startup keys. Inside an entry it
//! checks the config block only. The secrets, channels, definitions, MCP servers, git histories
//! and SQL seed checks live in the Python loader alone.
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

/// The keys a group or startup entry may carry (Python `STARTUP_KEYS`). The shared vectors pin
/// one admitted entry with every key, and the Python test checks that entry against its own set.
const STARTUP_KEYS: [&str; 10] = [
    "config",
    "channels",
    "secrets",
    "definitions",
    "mcp_servers",
    "break_glass",
    "git_histories",
    "sql",
    "keep_cors_origins",
    "synthetic_only",
];

/// Checks the groups and startup blocks of `manifest`, returning the refusal detail.
///
/// The groups map is checked first, then each group's additions under the label
/// `<family>/<group>`, then the startup block and each family's entry, in the order the Python
/// loader checks them.
pub(super) fn check_startup(manifest: &Value) -> Result<(), String> {
    let declared = |family: &str| {
        manifest
            .get("families")
            .and_then(Value::as_object)
            .is_some_and(|families| families.contains_key(family))
    };
    if let Some(groups) = manifest.get("groups") {
        let groups = groups
            .as_object()
            .filter(|groups| {
                groups
                    .iter()
                    .all(|(family, named)| declared(family) && named.is_object())
            })
            .ok_or_else(|| "groups must map manifest families to named groups".to_owned())?;
        for (family, named) in groups {
            for (group, additions) in named.as_object().into_iter().flatten() {
                check_entry(additions, &format!("{family}/{group}"))?;
            }
        }
    }
    let Some(startup) = manifest.get("startup") else {
        return Ok(());
    };
    if manifest.get("schema_version").and_then(Value::as_u64) != Some(3) {
        return Err("startup is valid only in schema 3".to_owned());
    }
    let startup = startup
        .as_object()
        .ok_or_else(|| "startup must be an object keyed by family".to_owned())?;
    for (family, entry) in startup {
        if !declared(family) {
            return Err(format!(
                "startup names family '{family}', which the manifest does not declare"
            ));
        }
        check_entry(entry, family)?;
    }
    Ok(())
}

/// Checks one group or startup entry: an object with only the startup keys, then its config.
fn check_entry(entry: &Value, family: &str) -> Result<(), String> {
    let entry = entry
        .as_object()
        .ok_or_else(|| format!("startup '{family}' must be an object"))?;
    if let Some(unknown) = entry
        .keys()
        .filter(|key| !STARTUP_KEYS.contains(&key.as_str()))
        .min()
    {
        return Err(format!("startup '{family}' has unknown key '{unknown}'"));
    }
    let Some(config) = entry.get("config") else {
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
