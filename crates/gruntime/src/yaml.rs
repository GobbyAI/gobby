//! Imported config documents, read as YAML 1.2 by `yaml_serde`.
//!
//! PyYAML reads YAML 1.1, so some plain scalars differ (`yes`, `0755`, `12:30`, `1e5`).
//! `tests/contracts/config_known_bad.json` lists them with the value this module gives.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};

use crate::json::{Json, float_repr};

/// Why a document was not read. No variant holds the document's text, because an
/// imported document can hold plaintext secrets and the library's own messages quote it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum YamlError {
    /// The first mapping key that is not a string, as Python's `str()` writes it.
    #[error("Configuration keys must be strings")]
    NonStringKey(String),
    #[error("Invalid YAML at line {line}, column {column}")]
    Syntax { line: usize, column: usize },
    /// More than 128 collections open at once, the library's own limit.
    #[error("Invalid YAML at line {line}, column {column}")]
    NestingLimit { line: usize, column: usize },
    /// More than 100 alias reads for each node of the document, the library's own limit.
    #[error("Invalid YAML: repetition limit exceeded")]
    RepetitionLimit,
    #[error(
        "Invalid YAML: deserializing from YAML containing more than one document is not supported"
    )]
    MultipleDocuments,
    /// A library error with no position that none of the variants above names.
    #[error("Invalid YAML")]
    Unreadable,
}

/// The one document in `text`; an empty text is null.
pub fn load(text: &str) -> Result<Json, YamlError> {
    let non_string_key = RefCell::new(None);
    Node {
        non_string_key: &non_string_key,
    }
    .deserialize(serde_yaml::Deserializer::from_str(text))
    .map_err(|error| match non_string_key.take() {
        Some(key) => YamlError::NonStringKey(key),
        None => classify(&error),
    })
}

/// `yaml_serde` keeps its error kinds private, so the limits are told by their whole
/// text. No other error has that text: a message about a node starts with its path.
fn classify(error: &serde_yaml::Error) -> YamlError {
    const NESTING: &str = "recursion limit exceeded";
    let text = error.to_string();
    let Some(location) = error.location() else {
        return match text.as_str() {
            "repetition limit exceeded" => YamlError::RepetitionLimit,
            "deserializing from YAML containing more than one document is not supported" => {
                YamlError::MultipleDocuments
            }
            _ => YamlError::Unreadable,
        };
    };
    let (line, column) = (location.line(), location.column());
    // The library leaves out the position of a document's first character.
    if text == NESTING || text == format!("{NESTING} at line {line} column {column}") {
        YamlError::NestingLimit { line, column }
    } else {
        YamlError::Syntax { line, column }
    }
}

/// Reads one node. A tag that starts with `!` reaches `visit_enum`, which both visitors
/// leave to serde's refusal.
#[derive(Clone, Copy)]
struct Node<'a> {
    non_string_key: &'a RefCell<Option<String>>,
}

impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Json;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node<'_> {
    type Value = Json;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an untagged YAML node")
    }

    fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    /// An empty document.
    fn visit_none<E>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Json, E> {
        Ok(Json::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Json, E> {
        Ok(Json::Int(value.to_string()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Json, E> {
        Ok(Json::Int(value.to_string()))
    }

    fn visit_i128<E>(self, value: i128) -> Result<Json, E> {
        Ok(Json::Int(value.to_string()))
    }

    fn visit_u128<E>(self, value: u128) -> Result<Json, E> {
        Ok(Json::Int(value.to_string()))
    }

    /// The library rounds a whole number outside its 128-bit range to a float, so a finite
    /// float that large is refused.
    fn visit_f64<E: Error>(self, value: f64) -> Result<Json, E> {
        if value.is_finite() && (value <= i128::MIN as f64 || value >= u128::MAX as f64) {
            return Err(E::custom("the number is outside the 128-bit range"));
        }
        Ok(Json::Float(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Json, E> {
        Ok(Json::Str(value.to_string()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    /// A repeated key keeps its first position and its last value, as a Python dict does.
    fn visit_map<A: MapAccess<'de>>(self, mut mapping: A) -> Result<Json, A::Error> {
        let mut entries: Vec<(String, Json)> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        while let Some(key) = mapping.next_key_seed(Key(self))? {
            let value = mapping.next_value_seed(self)?;
            match positions.get(&key) {
                Some(&position) => entries[position].1 = value,
                None => {
                    positions.insert(key.clone(), entries.len());
                    entries.push((key, value));
                }
            }
        }
        Ok(Json::Object(entries))
    }
}

/// Reads one mapping key, and records the key that is a scalar but no string.
struct Key<'a>(Node<'a>);

impl Key<'_> {
    fn refuse<E: Error>(self, key: String) -> Result<String, E> {
        self.0.non_string_key.replace(Some(key));
        Err(E::custom("the key is not a string"))
    }
}

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Key<'_> {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E>(self, value: &str) -> Result<String, E> {
        Ok(value.to_string())
    }

    fn visit_unit<E: Error>(self) -> Result<String, E> {
        self.refuse("None".to_string())
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<String, E> {
        self.refuse(if value { "True" } else { "False" }.to_string())
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<String, E> {
        self.refuse(value.to_string())
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<String, E> {
        self.refuse(value.to_string())
    }

    fn visit_i128<E: Error>(self, value: i128) -> Result<String, E> {
        self.refuse(value.to_string())
    }

    fn visit_u128<E: Error>(self, value: u128) -> Result<String, E> {
        self.refuse(value.to_string())
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<String, E> {
        self.refuse(float_repr(value))
    }
}
