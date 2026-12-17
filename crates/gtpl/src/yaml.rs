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

use serde::Deserializer;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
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
    // The parser may omit the location. Strip it from the expected type only,
    // since the input scalar can contain the same text.
    let (invalid, expected) = reason.rsplit_once(", expected ")?;
    let expected = expected
        .split_once(" at line ")
        .map_or(expected, |(kind, _)| kind);
    if expected == "any YAML value"
        && invalid.contains("invalid type: integer `")
        && ["` as u128", "` as i128"]
            .into_iter()
            .any(|suffix| invalid.ends_with(suffix))
    {
        return Some("YAML integer outside native range");
    }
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

pub(crate) fn decode_bounded(text: &str, max_decoded_bytes: usize) -> Result<Value, String> {
    let mut remaining = max_decoded_bytes;
    ExpandedBudget(&mut remaining)
        .deserialize(serde_yaml::Deserializer::from_str(text))
        .map_err(|error| error.to_string())?;
    decode(text)
}

// Walk expanded nodes before allocating the YAML value tree. The regular
// decoder still owns duplicate-key checks and JSON conversion.
struct ExpandedBudget<'a>(&'a mut usize);

impl ExpandedBudget<'_> {
    fn charge<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        *self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or_else(|| E::custom("expanded YAML exceeds the decoded size budget"))?;
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for ExpandedBudget<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(mut self, deserializer: D) -> Result<(), D::Error> {
        // Count every expanded node, including nodes with no scalar text.
        self.charge(size_of::<Yaml>())?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ExpandedBudget<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an untagged YAML value within the decoded size budget")
    }

    fn visit_str<E: de::Error>(mut self, value: &str) -> Result<(), E> {
        self.charge(value.len())
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        while items.next_element_seed(ExpandedBudget(self.0))?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        while entries.next_key_seed(ExpandedBudget(self.0))?.is_some() {
            entries.next_value_seed(ExpandedBudget(self.0))?;
        }
        Ok(())
    }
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
mod bounded_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bounded_decoding_charges_scalar_utf8_bytes() {
        let budget = size_of::<Yaml>() + "café".len();
        assert_eq!(decode_bounded("café", budget).unwrap(), json!("café"));
        assert!(
            decode_bounded("café", budget - 1)
                .unwrap_err()
                .contains("expanded YAML exceeds the decoded size budget")
        );
    }

    #[test]
    fn bounded_decoding_charges_collection_nodes() {
        let budget = 3 * size_of::<Yaml>();
        assert_eq!(
            decode_bounded("[true, 1]", budget).unwrap(),
            json!([true, 1])
        );
        assert!(
            decode_bounded("[true, 1]", budget - 1)
                .unwrap_err()
                .contains("expanded YAML exceeds the decoded size budget")
        );
    }

    #[test]
    fn bounded_decoding_preserves_merge_precedence() {
        let yaml = "defaults: &defaults {value: 1, enabled: true}\nitem: {<<: *defaults, value: 2}";
        let decoded = decode_bounded(yaml, 4 * 1024).unwrap();
        assert_eq!(decoded["item"], json!({"value": 2, "enabled": true}));
    }

    #[test]
    fn bounded_decoding_counts_each_alias_use() {
        let yaml = "base: &base café\nfirst: *base\nsecond: *base";
        let budget = 7 * size_of::<Yaml>() + "basefirstsecond".len() + 3 * "café".len();
        assert_eq!(
            decode_bounded(yaml, budget).unwrap(),
            json!({"base": "café", "first": "café", "second": "café"})
        );
        assert!(
            decode_bounded(yaml, budget - 1)
                .unwrap_err()
                .contains("expanded YAML exceeds the decoded size budget")
        );
    }
}

#[cfg(test)]
#[path = "yaml_tests.rs"]
mod tests;
