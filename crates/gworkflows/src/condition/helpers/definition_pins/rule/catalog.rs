use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use gobby_assets::BUNDLED;
use serde_yaml::Value as Yaml;

use super::super::load_yaml;
use crate::condition::value::{Value, str_value};

// These assets are immutable for the lifetime of the process. Cache a failed
// parse too, so a malformed catalog cannot become an empty or partial catalog.
static NAMES: LazyLock<Option<Arc<BTreeSet<String>>>> = LazyLock::new(load_names);

pub(super) fn names() -> Option<Arc<BTreeSet<String>>> {
    NAMES.clone()
}

fn load_names() -> Option<Arc<BTreeSet<String>>> {
    let mut names = BTreeSet::new();
    for (path, bytes) in BUNDLED.under("workflows") {
        if !path.ends_with(".yaml") || path.split('/').any(|part| part == "deprecated") {
            continue;
        }
        let source = std::str::from_utf8(bytes).ok()?;
        let Some(document) = load_yaml(source).ok()?.filter(Yaml::is_mapping) else {
            continue;
        };
        if let Some(name) = document.get("name").and_then(Yaml::as_str) {
            names.insert(name.to_owned());
        }
        if let Some(rules) = document.get("rules").and_then(Yaml::as_mapping) {
            for name in rules.keys() {
                names.insert(rule_name(name)?);
            }
        }
    }
    names.remove("default");
    Some(Arc::new(names))
}

fn rule_name(key: &Yaml) -> Option<String> {
    match key {
        Yaml::String(name) => Some(name.clone()),
        Yaml::Null => Some("None".to_owned()),
        Yaml::Bool(flag) => str_value(&Value::Bool(*flag)).ok(),
        Yaml::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(integer.to_string())
            } else if let Some(integer) = number.as_u64() {
                Some(integer.to_string())
            } else {
                str_value(&Value::Float(number.as_f64()?)).ok()
            }
        }
        _ => None,
    }
}
