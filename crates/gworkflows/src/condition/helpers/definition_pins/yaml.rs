//! `_load_yaml` and `_yaml_pins` (`condition_helpers_definition_pins.py:93-114,340-344`).
//!
//! Python loads YAML 1.1 (`yaml.safe_load`) and this loader YAML 1.2. Only the errors Python
//! also raises as `yaml.YAMLError` yield no document: a scanner or parser error, an unknown
//! anchor and a second document. Every other answer that could differ refuses the source, so a
//! loader difference never becomes no pins: the nesting limit (Python's composer raises
//! `RecursionError`, which keeps the guard), the alias-expansion limit, a duplicate key (Python
//! keeps the last), a merge key (Python merges), and a name the two resolve differently as a
//! plain scalar (`on`, `yes`, `0o7`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_yaml::{Mapping, Value};

use super::{PinRefusal, SELECTION_FIELDS};

/// The error kinds `yaml.safe_load` raises too. `serde_yaml::Error` exposes no kind, so its
/// `Debug` form names it; the edge is pinned exactly for that reason.
const NO_DOCUMENT: [&str; 4] = [
    "Error { kind: SCANNER,",
    "Error { kind: PARSER,",
    "Error(\"unknown anchor\"",
    "Error(\"deserializing from YAML containing more than one document",
];

/// The nesting limit's `Debug` form.
const RECURSION: &str = "Error(\"recursion limit exceeded\"";

/// PyYAML's implicit resolvers (`resolver.py`) for every tag but `str`: a plain scalar matching
/// one is no string there.
static YAML11_NON_STRING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:",
        r"yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF",
        r"|~|null|Null|NULL|",
        r"|[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+",
        r"|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+",
        r"|[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9_]+(?:[eE][-+][0-9]+)?",
        r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
        r"|[0-9]{4}-[0-9]{2}-[0-9]{2}",
        r"|[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(?:[Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]*)?",
        r"(?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?",
        r"|<<|=",
        r")$",
    ))
    .expect("YAML 1.1 resolver pattern")
});

/// The YAML loader `definition_pins` uses; tests inject its refusals through it.
pub type YamlLoader<'p> = &'p dyn Fn(&str) -> Result<Option<Value>, PinRefusal>;

/// `yaml.safe_load(source)`, `None` where Python raises `yaml.YAMLError`.
pub fn load(source: &str) -> Result<Option<Value>, PinRefusal> {
    match serde_yaml::from_str::<Value>(source) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let kind = format!("{error:?}");
            if NO_DOCUMENT.iter().any(|prefix| kind.starts_with(prefix)) {
                Ok(None)
            } else if kind.starts_with(RECURSION) {
                Err(PinRefusal::Depth)
            } else {
                Err(PinRefusal::Resource)
            }
        }
    }
}

/// `_yaml_pins(data, names)`, refused where the two YAML versions could disagree.
pub(super) fn pins(
    source: &str,
    data: &Option<Value>,
    names: &BTreeSet<String>,
) -> Result<Vec<String>, PinRefusal> {
    let mut pins = Vec::new();
    let Some(data) = data else {
        return Ok(pins);
    };
    if names
        .iter()
        .any(|name| source.contains(name.as_str()) && resolves_apart(name))
    {
        return Err(PinRefusal::Resource);
    }
    collect(data, names, &mut pins)?;
    Ok(pins)
}

/// Whether `name`, written as a plain scalar, is a string in neither or only one YAML version.
fn resolves_apart(name: &str) -> bool {
    YAML11_NON_STRING.is_match(name)
        || !matches!(serde_yaml::from_str::<Value>(name), Ok(Value::String(text)) if text == name)
}

fn collect(
    data: &Value,
    names: &BTreeSet<String>,
    pins: &mut Vec<String>,
) -> Result<(), PinRefusal> {
    match data {
        Value::Mapping(mapping) => collect_mapping(mapping, names, pins)?,
        Value::Sequence(items) => {
            for item in items {
                collect(item, names, pins)?;
            }
        }
        Value::Tagged(tagged) => collect(&tagged.value, names, pins)?,
        _ => {}
    }
    Ok(())
}

fn collect_mapping(
    mapping: &Mapping,
    names: &BTreeSet<String>,
    pins: &mut Vec<String>,
) -> Result<(), PinRefusal> {
    if mapping.contains_key("<<") {
        return Err(PinRefusal::Resource);
    }
    let definition = mapping.keys().any(|key| {
        matches!(
            key.as_str(),
            Some("prompts" | "steps" | "effects" | "event")
        )
    }) || matches!(
        mapping.get("type").and_then(Value::as_str),
        Some("agent" | "rule" | "workflow" | "pipeline")
    );
    for (key, value) in mapping {
        let key = key.as_str();
        let selector = matches!(key, Some("include" | "exclude"));
        let field = key.is_some_and(|key| SELECTION_FIELDS.contains(&key));
        if field || (key == Some("name") && definition) || selector {
            let items = match value {
                Value::Sequence(items) => items.iter().collect(),
                other => vec![other],
            };
            for item in items.into_iter().filter_map(Value::as_str) {
                if selector && !item.starts_with("name:") {
                    continue;
                }
                let identifier = item.strip_prefix("name:").unwrap_or(item);
                if names.contains(identifier) {
                    pins.push(format!("definition:{identifier}"));
                }
            }
        }
        if let (Some("rules"), Value::Mapping(rules)) = (key, value) {
            for name in rules.keys().filter_map(Value::as_str) {
                if names.contains(name) {
                    pins.push(format!("definition:{name}"));
                }
            }
        }
        if key != Some("prompts") {
            collect(value, names, pins)?;
        }
    }
    Ok(())
}
