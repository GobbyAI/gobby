//! The classifier's configuration, read as Python's pydantic models read the same JSON.
//!
//! A configuration and its rows are JSON objects without unknown keys, and a repeated key
//! keeps its last value. A boolean is also read from 0, 1 and pydantic's words for one.
//! Ids and labels lose their surrounding whitespace and may not be empty, and a matcher
//! with bounded inputs names its languages.
//!
//! Two JSON texts that Python accepts are refused here, because the JSON reader refuses
//! them before any member is looked at. One has a lone surrogate escape in a string, which
//! has no UTF-8 form. The other has `NaN`, an infinity or a float that overflows a double
//! under a key that is repeated later, whose earlier value Python never checks.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::admission::is_py_space;

/// How a wrapper rule exposes the command it runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WrapperKind {
    /// The inner command follows the prefix words and the wrapper's options.
    #[default]
    Prefix,
    /// The inner command follows the delimiter word.
    Delimiter,
    /// The single word after the prefix is a shell command string.
    CommandString,
}

/// One command wrapper that exposes an inner validation command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationCommandWrapper {
    /// Stable wrapper id, recorded in a match's wrapper chain.
    pub id: String,
    /// Human-readable wrapper label.
    pub label: String,
    /// Command prefixes the wrapper answers to.
    pub prefixes: Vec<String>,
    /// How the inner command is found.
    pub kind: WrapperKind,
    /// The word that ends a delimiter wrapper's own arguments.
    pub delimiter: String,
    /// Wrapper options that consume the word after them.
    pub strip_options_with_values: Vec<String>,
}

/// One validation command matcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationCommandMatcher {
    /// Stable matcher id.
    pub id: String,
    /// Human-readable matcher label.
    pub label: String,
    /// Whether the matcher takes part in classification.
    pub enabled: bool,
    /// Languages the command validates.
    pub languages: Vec<String>,
    /// The command reads only `languages` code plus data and unindexed files.
    pub bounded_inputs: bool,
    /// Validation categories the command proves.
    pub categories: Vec<String>,
    /// Command prefixes the matcher answers to.
    pub prefixes: Vec<String>,
    /// Arguments that must all be present.
    pub required_args_all: Vec<String>,
    /// Arguments of which one must be present.
    pub required_args_any: Vec<String>,
    /// Arguments that refuse the match.
    pub forbidden_args_any: Vec<String>,
    /// Arguments that make the command run no validation.
    pub non_executing_args_any: Vec<String>,
    /// Arguments that make the evidence need execution confirmation.
    pub evidence_weakening_args_any: Vec<String>,
    /// Prefixes after which a bare argument weakens the evidence.
    pub evidence_weakening_bare_args_after: Vec<String>,
}

/// Configuration for validation command recognition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationDetectionConfig {
    /// Whether classification runs at all.
    pub enabled: bool,
    /// Whether the built-in matchers take part.
    pub builtin_matchers_enabled: bool,
    /// Built-in matcher ids left out.
    pub disabled_builtin_matcher_ids: Vec<String>,
    /// Extra prefix wrappers, given as command words.
    pub recognized_wrappers: Vec<String>,
    /// Extra wrapper rules, applied after the default rules.
    pub wrapper_rules: Vec<ValidationCommandWrapper>,
    /// Matchers applied after the built-ins.
    pub custom_matchers: Vec<ValidationCommandMatcher>,
}

/// The default separator for a validation command wrapper.
pub fn default_delimiter() -> String {
    "--".to_owned()
}

impl<'de> Deserialize<'de> for ValidationCommandWrapper {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read_model(Value::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<'de> Deserialize<'de> for ValidationCommandMatcher {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read_model(Value::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<'de> Deserialize<'de> for ValidationDetectionConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read_model(Value::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// A struct read from the members of one JSON object, taking each member it knows.
trait Model: Sized {
    fn read(members: &mut Members) -> Result<Self, String>;
}

impl Model for ValidationCommandWrapper {
    fn read(members: &mut Members) -> Result<Self, String> {
        Ok(Self {
            id: members.required("id", "wrapper id is required")?,
            label: members.required("label", "wrapper label is required")?,
            prefixes: members.strings("prefixes")?,
            kind: members.kind("kind")?,
            delimiter: members
                .string("delimiter")?
                .unwrap_or_else(default_delimiter),
            strip_options_with_values: members.strings("strip_options_with_values")?,
        })
    }
}

impl Model for ValidationCommandMatcher {
    fn read(members: &mut Members) -> Result<Self, String> {
        let matcher = Self {
            id: members.required("id", "matcher id is required")?,
            label: members.required("label", "matcher label is required")?,
            enabled: members.boolean("enabled", true)?,
            languages: members.strings("languages")?,
            bounded_inputs: members.boolean("bounded_inputs", false)?,
            categories: members.strings("categories")?,
            prefixes: members.strings("prefixes")?,
            required_args_all: members.strings("required_args_all")?,
            required_args_any: members.strings("required_args_any")?,
            forbidden_args_any: members.strings("forbidden_args_any")?,
            non_executing_args_any: members.strings("non_executing_args_any")?,
            evidence_weakening_args_any: members.strings("evidence_weakening_args_any")?,
            evidence_weakening_bare_args_after: members
                .strings("evidence_weakening_bare_args_after")?,
        };
        if matcher.bounded_inputs && matcher.languages.is_empty() {
            return Err("bounded_inputs requires languages".to_owned());
        }
        Ok(matcher)
    }
}

impl Model for ValidationDetectionConfig {
    fn read(members: &mut Members) -> Result<Self, String> {
        Ok(Self {
            enabled: members.boolean("enabled", true)?,
            builtin_matchers_enabled: members.boolean("builtin_matchers_enabled", true)?,
            disabled_builtin_matcher_ids: members.strings("disabled_builtin_matcher_ids")?,
            recognized_wrappers: members.strings("recognized_wrappers")?,
            wrapper_rules: members.models("wrapper_rules")?,
            custom_matchers: members.models("custom_matchers")?,
        })
    }
}

/// Read a model from an object, refusing any other value and any member left over.
fn read_model<T: Model>(value: Value) -> Result<T, String> {
    let Value::Object(members) = value else {
        return Err("input should be an object".to_owned());
    };
    let mut members = Members(members);
    let model = T::read(&mut members)?;
    match members.0.keys().next() {
        Some(name) => Err(format!("{name}: extra inputs are not permitted")),
        None => Ok(model),
    }
}

/// The members of an object not read yet. A missing member reads as its default.
struct Members(Map<String, Value>);

impl Members {
    fn string(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.0.remove(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(format!("{name}: input should be a string")),
        }
    }

    /// A string trimmed as `str.strip` trims it, refusing an empty one with `reason`.
    fn required(&mut self, name: &str, reason: &str) -> Result<String, String> {
        let text = self
            .string(name)?
            .ok_or_else(|| format!("{name}: field required"))?;
        let text = text.trim_matches(is_py_space);
        if text.is_empty() {
            return Err(reason.to_owned());
        }
        Ok(text.to_owned())
    }

    /// A boolean as pydantic reads one outside strict mode: also the numbers 0 and 1, and
    /// its words for true and false in any ASCII case.
    fn boolean(&mut self, name: &str, default: bool) -> Result<bool, String> {
        let is_one_of =
            |text: &str, words: [&str; 6]| words.iter().any(|word| text.eq_ignore_ascii_case(word));
        let read = match self.0.remove(name) {
            None => Some(default),
            Some(Value::Bool(value)) => Some(value),
            Some(Value::Number(number)) => match number.as_f64() {
                Some(0.0) => Some(false),
                Some(1.0) => Some(true),
                _ => None,
            },
            Some(Value::String(text)) => {
                if is_one_of(&text, ["1", "on", "t", "true", "y", "yes"]) {
                    Some(true)
                } else if is_one_of(&text, ["0", "off", "f", "false", "n", "no"]) {
                    Some(false)
                } else {
                    None
                }
            }
            Some(_) => None,
        };
        read.ok_or_else(|| format!("{name}: input should be a boolean"))
    }

    fn kind(&mut self, name: &str) -> Result<WrapperKind, String> {
        match self.string(name)? {
            None => Ok(WrapperKind::default()),
            Some(text) => serde_json::from_value(Value::String(text))
                .map_err(|error| format!("{name}: {error}")),
        }
    }

    fn list(&mut self, name: &str) -> Result<Vec<Value>, String> {
        match self.0.remove(name) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) => Ok(items),
            Some(_) => Err(format!("{name}: input should be a list")),
        }
    }

    fn strings(&mut self, name: &str) -> Result<Vec<String>, String> {
        self.list(name)?
            .into_iter()
            .map(|item| match item {
                Value::String(text) => Ok(text),
                _ => Err(format!("{name}: every item should be a string")),
            })
            .collect()
    }

    fn models<T: Model>(&mut self, name: &str) -> Result<Vec<T>, String> {
        self.list(name)?
            .into_iter()
            .map(|item| read_model(item).map_err(|error| format!("{name}: {error}")))
            .collect()
    }
}
