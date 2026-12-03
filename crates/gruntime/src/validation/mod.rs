//! Per-key config validation: `ConfigMutations._validate_value` over the generated
//! carrier (`assets/runtime_config_validation.json`), which serializes every registry
//! spec's pydantic core schema and `DaemonConfig`'s.
//!
//! A schema that reaches a validator function is refused as [`ValueError::Unported`]
//! until that function's port lands.

mod interpret;
mod messages;
mod schema;

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use gobby_core::config::decode_dynamic_segment;
pub use schema::SchemaError;
use schema::{Schema, items, member, text};

use crate::json::{self, Json};
use crate::pystr::repr;

const CARRIER: &str = include_str!("../../assets/runtime_config_validation.json");

/// The parsed carrier.
#[derive(Debug)]
pub struct Carrier {
    pydantic: String,
    pydantic_core: String,
    specs: Vec<Spec>,
    exact: HashMap<String, usize>,
    candidate: Schema,
    functions: Vec<String>,
}

/// One registry spec: an exact key or a pattern.
#[derive(Debug)]
pub struct Spec {
    key: String,
    pattern: bool,
    visibility: String,
    activation: String,
    schema: Schema,
    fields: Vec<(String, Schema)>,
}

impl Spec {
    /// The exact key, or the pattern with `{placeholder}` segments.
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn is_pattern(&self) -> bool {
        self.pattern
    }

    pub fn visibility(&self) -> &str {
        &self.visibility
    }

    pub fn activation(&self) -> &str {
        &self.activation
    }

    /// `ConfigPatternSpec.match`: the decoded placeholders when `key` matches.
    fn matches(&self, key: &str) -> Option<HashMap<&str, String>> {
        let pattern: Vec<&str> = self.key.split('.').collect();
        let parts: Vec<&str> = key.split('.').collect();
        if pattern.len() != parts.len() {
            return None;
        }
        let mut matched = HashMap::new();
        for (expected, actual) in pattern.into_iter().zip(parts) {
            match expected
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
            {
                Some(name) => {
                    matched.insert(name, decode_dynamic_segment(actual).ok()?);
                }
                None if expected != actual => return None,
                None => {}
            }
        }
        if !self.fields.is_empty() {
            let field = matched.get("field")?;
            if !self.fields.iter().any(|(name, _)| name == field) {
                return None;
            }
        }
        Some(matched)
    }

    /// The schema `_validate_value` applies to `key`.
    fn schema_for(
        &self,
        key: &str,
        matched: &HashMap<&str, String>,
    ) -> Result<&Schema, ValueError> {
        if !self.pattern || self.fields.is_empty() {
            return Ok(&self.schema);
        }
        matched
            .get("field")
            .and_then(|field| self.fields.iter().find(|(name, _)| name == field))
            .map(|(_, schema)| schema)
            .ok_or_else(|| ValueError::UnsupportedField(key.to_string()))
    }
}

impl Carrier {
    fn load(source: &str) -> Result<Self, SchemaError> {
        let document =
            json::parse(source.as_bytes()).map_err(|err| schema_error(err.to_string()))?;
        let specs: Vec<Spec> = items(&document, "specs")?
            .iter()
            .map(|entry| {
                Ok(Spec {
                    key: text(entry, "key")?.to_string(),
                    pattern: matches!(member(entry, "pattern"), Some(Json::Bool(true))),
                    visibility: text(entry, "visibility")?.to_string(),
                    activation: text(entry, "activation")?.to_string(),
                    schema: Schema::parse(schema::required(entry, "schema")?)?,
                    fields: items(entry, "fields")?
                        .iter()
                        .map(|field| {
                            Ok((
                                text(field, "name")?.to_string(),
                                Schema::parse(schema::required(field, "schema")?)?,
                            ))
                        })
                        .collect::<Result<_, SchemaError>>()?,
                })
            })
            .collect::<Result<_, SchemaError>>()?;
        let exact = specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| !spec.pattern)
            .map(|(index, spec)| (spec.key.clone(), index))
            .collect();
        let functions = items(&document, "functions")?
            .iter()
            .map(|name| match name {
                Json::Str(name) => Ok(name.clone()),
                _ => Err(schema_error("a function name is not a string")),
            })
            .collect::<Result<_, SchemaError>>()?;
        Ok(Carrier {
            pydantic: text(&document, "pydantic")?.to_string(),
            pydantic_core: text(&document, "pydanticCore")?.to_string(),
            specs,
            exact,
            candidate: Schema::parse(schema::required(&document, "candidate")?)?,
            functions,
        })
    }

    pub fn pydantic(&self) -> &str {
        &self.pydantic
    }

    pub fn pydantic_core(&self) -> &str {
        &self.pydantic_core
    }

    pub fn specs(&self) -> &[Spec] {
        &self.specs
    }

    /// The carrier's recorded list of functions reachable from `DaemonConfig`.
    pub fn functions(&self) -> &[String] {
        &self.functions
    }

    /// The functions a walk of the candidate schema reaches.
    pub fn reachable_functions(&self) -> BTreeSet<String> {
        self.candidate.functions.clone()
    }

    /// The functions per-key validation can reach: every spec's schema, and each
    /// pattern spec's field schemas.
    pub fn per_key_functions(&self) -> BTreeSet<String> {
        let mut functions = BTreeSet::new();
        for spec in &self.specs {
            functions.extend(spec.schema.functions.iter().cloned());
            if spec.pattern {
                for (_, schema) in &spec.fields {
                    functions.extend(schema.functions.iter().cloned());
                }
            }
        }
        functions
    }

    /// `ConfigRegistry.resolve`: the exact spec, else the one pattern that matches.
    fn resolve<'a>(
        &'a self,
        key: &str,
    ) -> Result<(&'a Spec, HashMap<&'a str, String>), ValueError> {
        if let Some(&index) = self.exact.get(key) {
            return Ok((&self.specs[index], HashMap::new()));
        }
        let mut matches = self
            .specs
            .iter()
            .filter(|spec| spec.pattern)
            .filter_map(|spec| spec.matches(key).map(|matched| (spec, matched)));
        match (matches.next(), matches.next()) {
            (Some(found), None) => Ok(found),
            (Some(_), Some(_)) => Err(ValueError::AmbiguousKey(key.to_string())),
            (None, _) => Err(ValueError::UnknownKey(key.to_string())),
        }
    }
}

fn schema_error(message: impl Into<String>) -> SchemaError {
    SchemaError::new(message)
}

/// The embedded carrier, parsed on first use.
pub fn carrier() -> &'static Carrier {
    static PARSED: OnceLock<Carrier> = OnceLock::new();
    PARSED.get_or_init(|| {
        Carrier::load(CARRIER).expect("the embedded carrier is generated and tested with this port")
    })
}

/// Why a value is refused for a key.
#[derive(Debug, thiserror::Error)]
pub enum ValueError {
    #[error("{}", repr(.0))]
    UnknownKey(String),
    #[error("Ambiguous configuration key: {0}")]
    AmbiguousKey(String),
    #[error("Unsupported patterned configuration key {}", repr(.0))]
    UnsupportedField(String),
    #[error("Invalid value for configuration key {}: non-finite floats are not valid JSON values", repr(.0))]
    NonFinite(String),
    #[error("Invalid value for configuration key {}: {detail}", repr(.key))]
    Invalid { key: String, detail: String },
    #[error("configuration key {} reaches validator functions not ported yet: {}", repr(.key), .functions.join(", "))]
    Unported { key: String, functions: Vec<String> },
}

/// `ConfigMutations._validate_value(spec, key, value)`: the value to store for `key`,
/// or the refusal with Python's message (`_validation_detail` form for pydantic errors).
pub fn validate_value(key: &str, value: &Json) -> Result<Json, ValueError> {
    let carrier = carrier();
    let (spec, matched) = carrier.resolve(key)?;
    let schema = spec.schema_for(key, &matched)?;
    if !finite(value) {
        return Err(ValueError::NonFinite(key.to_string()));
    }
    if !schema.functions.is_empty() {
        return Err(ValueError::Unported {
            key: key.to_string(),
            functions: schema.functions.iter().cloned().collect(),
        });
    }
    interpret::validate(schema, value).map_err(|errors| ValueError::Invalid {
        key: key.to_string(),
        detail: messages::detail(&errors),
    })
}

fn finite(value: &Json) -> bool {
    match value {
        Json::Float(number) => number.is_finite(),
        Json::Array(values) => values.iter().all(finite),
        Json::Object(entries) => entries.iter().all(|(_, value)| finite(value)),
        _ => true,
    }
}
