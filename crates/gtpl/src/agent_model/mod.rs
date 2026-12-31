//! The validated agent definition body shared by each publication and check path.
//!
//! Ports `AgentDefinitionBody` (`workflows/agent_models.py:149-503`) with its nested models.
//! A valid body's `normalized()` value is Python's `model_dump(mode="json")`, and an invalid
//! one returns pydantic's ordered `(location, message)` errors.

mod engine;
pub(crate) mod python;
mod rules;
mod schema;
use crate::yaml;

use std::path::Path;
use std::{fmt, fs, io};

use gobby_core::capabilities::holds_capability;
use serde_json::{Map, Value};

/// How a body treats fields no model declares.
#[derive(Debug, Clone, Copy)]
pub enum InputMode {
    /// Stored bodies and files drop them (`extra="ignore"`).
    IgnoreExtras,
    /// Generic CRUD refuses them on every model (`workflows/definitions.py:882`).
    RejectExtras,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    pub location: Vec<String>,
    pub message: String,
}

/// Ordinary presentation metadata supplied by a row reader.
/// This projection neither reads the definition body nor decides access.
pub struct AgentRowMetadata<'a> {
    pub source: &'a str,
    pub enabled: bool,
    pub db_id: &'a str,
    /// The reader supplies the canonical ISO 8601 timestamp, if any.
    pub deleted_at: Option<&'a str>,
    pub tags: Option<&'a [String]>,
    pub sources: Option<&'a [String]>,
    pub has_template_update: bool,
}

impl AgentRowMetadata<'_> {
    /// Project row metadata independently of the definition document.
    pub fn document(&self) -> Value {
        serde_json::json!({
            "source": self.source,
            "enabled": self.enabled,
            "db_id": self.db_id,
            "deleted_at": self.deleted_at,
            "tags": self.tags,
            "sources": self.sources,
            "has_template_update": self.has_template_update,
        })
    }
}

/// Present a UTC timestamp at database microsecond precision in Python's ISO format.
pub fn format_deleted_at(at: &chrono::DateTime<chrono::Utc>) -> String {
    let precision = if at.timestamp_subsec_micros() == 0 {
        chrono::SecondsFormat::Secs
    } else {
        chrono::SecondsFormat::Micros
    };
    at.to_rfc3339_opts(precision, false)
}

/// The raw body `resolve_agent` gives an unstored `default` (`agent_resolver.py:168-176`).
pub fn builtin_default() -> Value {
    serde_json::json!({
        "name": "default",
        "workflows": {"rule_selectors": {"include": ["tag:default"]}},
        "prompts": {"agent": "Work from the supplied task prompt."},
    })
}

pub struct AgentDefinitionBody {
    normalized: Value,
    capabilities: Vec<String>,
}

/// Names the definition only: the body can hold a plaintext `api_token`.
impl fmt::Debug for AgentDefinitionBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentDefinitionBody")
            .field("name", &self.normalized["name"])
            .finish_non_exhaustive()
    }
}

impl AgentDefinitionBody {
    pub fn validate(raw: Value, mode: InputMode) -> Result<Self, Vec<ValidationIssue>> {
        let engine = engine::Engine {
            forbid_extras: matches!(mode, InputMode::RejectExtras),
        };
        let mut issues = Vec::new();
        match engine.model(&schema::AGENT_BODY, raw, &[], &mut issues) {
            Some(normalized) if issues.is_empty() => {
                let capabilities = normalized["capabilities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                Ok(Self {
                    normalized,
                    capabilities,
                })
            }
            _ => Err(issues),
        }
    }

    /// [`Self::validate`] for a body stored as it is rather than normalized: drops the keys no
    /// field declares, and keeps the empty strings the validator replaces in the dict Python
    /// hands it.
    pub(crate) fn validate_stored(
        body: &mut Map<String, Value>,
    ) -> Result<(), Vec<ValidationIssue>> {
        let declared = schema::AGENT_BODY.fields;
        body.retain(|key, _| declared.iter().any(|field| field.name == key));
        rules::replace_empty_strings(body);
        Self::validate(Value::Object(body.clone()), InputMode::IgnoreExtras).map(drop)
    }

    pub fn normalized(&self) -> &Value {
        &self.normalized
    }

    /// Project the validated model into the definition document body, omitting
    /// null model fields while preserving arbitrary JSON data and field order.
    pub fn document_body(&self) -> Value {
        let mut body = self.normalized.clone();
        omit_model_nones(&schema::AGENT_BODY, &mut body);
        body
    }

    /// Serialize a validated body as an agent definition document.
    pub fn export_yaml(&self) -> Result<String, serde_yaml::Error> {
        let mut document = serde_json::json!({"type": "agent"});
        if let (Some(output), Value::Object(body)) =
            (document.as_object_mut(), self.document_body())
        {
            output.extend(body);
        }
        Ok(gobby_core::pyyaml::safe_dump(
            &gobby_core::json::Json::from(&document),
            gobby_core::pyyaml::KeyOrder::Insertion,
        ))
    }

    /// Whether this definition passes a restriction check; the wildcard passes every one.
    pub fn holds(&self, capability: &str) -> bool {
        holds_capability(&self.capabilities, capability)
    }

    /// Whether this definition names a behavior switch; the wildcard never does.
    pub fn declares(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|held| held == capability)
    }

    /// Whether an operator may activate this definition in the current session.
    pub fn supports_current_session_activation(&self) -> bool {
        let body = &self.normalized;
        body["enabled"] == true
            && body["surfaces"]
                .as_array()
                .is_some_and(|surfaces| surfaces.iter().any(|surface| surface == "persona"))
            && body["workflows"]["pipeline"]
                .as_str()
                .is_none_or(str::is_empty)
    }
}

/// `AgentWorkflows.model_validate(raw).model_dump()` for a stored body's `workflows` alone.
pub(crate) fn normalized_workflows(raw: Value) -> Result<Value, Vec<ValidationIssue>> {
    normalized(&schema::WORKFLOWS, raw)
}

/// The normalized `AgentStepWorkflowBody` alone, for a write of the step program.
pub(crate) fn normalized_step_workflow(raw: Value) -> Result<Value, Vec<ValidationIssue>> {
    normalized(&schema::STEP_WORKFLOW, raw)
}

fn normalized(model: &schema::Model, raw: Value) -> Result<Value, Vec<ValidationIssue>> {
    let engine = engine::Engine {
        forbid_extras: false,
    };
    let mut issues = Vec::new();
    match engine.model(model, raw, &[], &mut issues) {
        Some(normalized) if issues.is_empty() => Ok(normalized),
        _ => Err(issues),
    }
}

fn omit_model_nones(model: &schema::Model, value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.retain(|_, value| !value.is_null());
        for field in model.fields {
            if let Some(value) = fields.get_mut(field.name) {
                omit_type_nones(&field.ty, value);
            }
        }
    }
}

fn omit_type_nones(ty: &schema::Ty, value: &mut Value) {
    use schema::Ty;
    match (ty, value) {
        (Ty::Model(model), value) => omit_model_nones(model, value),
        (Ty::Optional(inner), value) => omit_type_nones(inner, value),
        (Ty::List(inner) | Ty::ListMin1(inner), Value::Array(values)) => {
            for value in values {
                omit_type_nones(inner, value);
            }
        }
        (Ty::DictOf(inner), Value::Object(values)) => {
            for value in values.values_mut() {
                omit_type_nones(inner, value);
            }
        }
        _ => {}
    }
}

/// Errors while resolving an embedded, inert agent definition document.
#[derive(Debug)]
pub enum EmbeddedDocumentError {
    InvalidName,
    Missing,
    Invalid(FileCheckError),
}

/// Resolve and validate a document from an immutable asset tree.
pub fn embedded_document(
    assets: &gobby_assets::AssetTree,
    name: &str,
) -> Result<AgentDefinitionBody, EmbeddedDocumentError> {
    let bytes = name.as_bytes();
    if bytes.len() > 128
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
    {
        return Err(EmbeddedDocumentError::InvalidName);
    }
    let asset = assets
        .get(&format!("workflows/agents/{name}.yaml"))
        .ok_or(EmbeddedDocumentError::Missing)?;
    let invalid = EmbeddedDocumentError::Invalid;
    let text = std::str::from_utf8(asset)
        .map_err(|error| invalid(FileCheckError::Decode(error.to_string())))?;
    let mut raw = yaml::decode(text).map_err(|error| invalid(FileCheckError::Decode(error)))?;
    if let Some(fields) = raw.as_object_mut() {
        fields
            .entry("name")
            .or_insert_with(|| Value::String(name.to_owned()));
    }
    AgentDefinitionBody::validate(raw, InputMode::IgnoreExtras)
        .map_err(|issues| invalid(FileCheckError::Invalid(issues)))
}

#[derive(Debug)]
pub enum FileCheckError {
    Read(io::Error),
    Decode(String),
    Invalid(Vec<ValidationIssue>),
}

/// Reads and validates one agent definition file as a stored body.
pub fn check_file(path: &Path) -> Result<AgentDefinitionBody, FileCheckError> {
    let bytes = fs::read(path).map_err(FileCheckError::Read)?;
    let text =
        String::from_utf8(bytes).map_err(|error| FileCheckError::Decode(error.to_string()))?;
    check_yaml(&text)
}

/// Decodes and validates one agent definition document as a stored body.
pub fn check_yaml(text: &str) -> Result<AgentDefinitionBody, FileCheckError> {
    let raw = yaml::decode(text).map_err(FileCheckError::Decode)?;
    AgentDefinitionBody::validate(raw, InputMode::IgnoreExtras).map_err(FileCheckError::Invalid)
}
