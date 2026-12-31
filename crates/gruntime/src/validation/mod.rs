//! Per-key config validation: `ConfigMutations._validate_value` over the generated
//! carrier (`assets/runtime_config_validation.json`), which serializes every registry
//! spec's pydantic core schema and `DaemonConfig`'s.
//!
//! Validator functions run as hand ports (`ports`). A validation that executes a
//! function with no port yet is refused as [`ValueError::Unported`].

pub mod candidate;
mod interpret;
mod messages;
mod ports;
mod schema;

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use gobby_core::config::decode_dynamic_segment;
use interpret::Refusal;
pub(crate) use messages::value_repr;
pub use ports::validate_endpoint_url;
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
    secrecy: String,
    /// The dotted `DaemonConfig` path, for keys that feed it.
    source_path: Option<String>,
    /// The placeholders appended to `source_path`, in order.
    placeholders: Vec<String>,
    /// The fields of a list-valued key's items that hold secret references.
    reference_fields: Vec<String>,
    schema: Schema,
    fields: Vec<FieldSpec>,
}

/// One field a `{field}` pattern or a structured key declares.
#[derive(Debug)]
struct FieldSpec {
    name: String,
    secrecy: String,
    schema: Schema,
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
            self.field(&matched)?;
        }
        Some(matched)
    }

    /// The field spec the `{field}` placeholder names.
    fn field(&self, matched: &HashMap<&str, String>) -> Option<&FieldSpec> {
        let name = matched.get("field")?;
        self.fields.iter().find(|field| field.name == *name)
    }

    /// `config_key_secrecy`: a pattern with no secrecy of its own takes its field's.
    fn secrecy(&self, matched: &HashMap<&str, String>) -> &str {
        match self.field(matched) {
            Some(field) if self.pattern && self.secrecy == "none" => &field.secrecy,
            _ => &self.secrecy,
        }
    }

    /// Whether the key stores a reference to a secret.
    pub(crate) fn is_reference(&self, matched: &HashMap<&str, String>) -> bool {
        self.secrecy(matched) == "reference"
    }

    /// `registry_is_secret`: whether the stored row is marked secret.
    pub(crate) fn is_secret(&self, matched: &HashMap<&str, String>) -> bool {
        self.secrecy(matched) != "none"
    }

    /// Whether the key is part of `DaemonConfig`.
    pub(crate) fn feeds_daemon(&self) -> bool {
        self.source_path.is_some()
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
        self.field(matched)
            .map(|field| &field.schema)
            .ok_or_else(|| ValueError::UnsupportedField(key.to_string()))
    }
}

/// A key's spec and decoded placeholders.
pub(crate) type Resolved = BorrowedResolved<'static>;
type BorrowedResolved<'a> = (&'a Spec, HashMap<&'a str, String>);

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
                    secrecy: text(entry, "secrecy")?.to_string(),
                    source_path: match schema::required(entry, "sourcePath")? {
                        Json::Null => None,
                        _ => Some(text(entry, "sourcePath")?.to_string()),
                    },
                    placeholders: strings(entry, "placeholders")?,
                    reference_fields: strings(entry, "referenceFields")?,
                    schema: Schema::parse(schema::required(entry, "schema")?)?,
                    fields: items(entry, "fields")?
                        .iter()
                        .map(|field| {
                            Ok(FieldSpec {
                                name: text(field, "name")?.to_string(),
                                secrecy: text(field, "secrecy")?.to_string(),
                                schema: Schema::parse(schema::required(field, "schema")?)?,
                            })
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
        let functions = strings(&document, "functions")?;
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

    /// The functions per-key validation can reach: each spec's schema, except that a
    /// field-scoped pattern spec validates only through its field schemas.
    pub fn per_key_functions(&self) -> BTreeSet<String> {
        let mut functions = BTreeSet::new();
        for spec in &self.specs {
            if spec.pattern && !spec.fields.is_empty() {
                for field in &spec.fields {
                    functions.extend(field.schema.functions.iter().cloned());
                }
            } else {
                functions.extend(spec.schema.functions.iter().cloned());
            }
        }
        functions
    }

    /// `ConfigRegistry.resolve`: the exact spec, else the one pattern that matches.
    pub(crate) fn resolve<'a>(&'a self, key: &str) -> Result<BorrowedResolved<'a>, ValueError> {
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

fn strings(object: &Json, name: &str) -> Result<Vec<String>, SchemaError> {
    items(object, name)?
        .iter()
        .map(|item| match item {
            Json::Str(item) => Ok(item.clone()),
            _ => Err(schema_error(format!("{name:?} holds a non-string"))),
        })
        .collect()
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
    validate_value_in(carrier(), key, value)
}

fn validate_value_in(registry: &Carrier, key: &str, value: &Json) -> Result<Json, ValueError> {
    let (spec, matched) = registry.resolve(key)?;
    let schema = spec.schema_for(key, &matched)?;
    if !finite(value) {
        return Err(ValueError::NonFinite(key.to_string()));
    }
    interpret::validate(schema, value).map_err(|refusal| match refusal {
        Refusal::Invalid(errors) => ValueError::Invalid {
            key: key.to_string(),
            detail: messages::detail(&errors),
        },
        Refusal::Unported(functions) => ValueError::Unported {
            key: key.to_string(),
            functions: functions.into_iter().collect(),
        },
    })
}

/// Why a value is refused for a model.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("the candidate schema names no model {}", repr(.0))]
    UnknownModel(String),
    /// `ConfigMutations._validation_detail` of the validation error.
    #[error("{0}")]
    Invalid(String),
    #[error("model {} reaches validator functions not ported yet: {}", repr(.model), .functions.join(", "))]
    Unported {
        model: String,
        functions: Vec<String>,
    },
}

/// `Model.model_validate_json(text, strict=True).model_dump(mode="json")` for the
/// model the candidate schema names `reference` (`module.QualName`).
pub fn validate_model(reference: &str, value: &Json) -> Result<Json, ModelError> {
    model(reference, value, messages::detail)
}

pub(crate) fn validate_model_preview(reference: &str, value: &Json) -> Result<Json, ModelError> {
    let name = reference.rsplit('.').next().unwrap_or(reference);
    model(reference, value, |errors| {
        messages::preview_detail(name, errors)
    })
}

/// [`validate_model`] whose refusal joins the error messages alone with `"; "`, as
/// `"; ".join(error["msg"] for error in exc.errors())` does.
pub fn validate_model_messages(reference: &str, value: &Json) -> Result<Json, ModelError> {
    model(reference, value, |errors| {
        errors
            .iter()
            .map(|error| error.kind.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    })
}

fn model(
    reference: &str,
    value: &Json,
    detail: impl FnOnce(&[messages::LineError]) -> String,
) -> Result<Json, ModelError> {
    let candidate = &carrier().candidate;
    let root = candidate
        .refs
        .get(reference)
        .ok_or_else(|| ModelError::UnknownModel(reference.to_string()))?;
    interpret::validate_node(candidate, root, value).map_err(|refusal| match refusal {
        Refusal::Invalid(errors) => ModelError::Invalid(detail(&errors)),
        Refusal::Unported(functions) => ModelError::Unported {
            model: reference.to_string(),
            functions: functions.into_iter().collect(),
        },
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
