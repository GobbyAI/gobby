//! Resolution and discovery of stored pipeline definitions.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use uuid::Uuid;

use crate::store::PipelineDefinitionRow;

#[derive(Debug, PartialEq)]
pub struct DiscoveredPipeline {
    pub id: Uuid,
    pub name: String,
    pub is_project: bool,
    pub definition: Value,
}

pub fn resolve(
    _rows: &[PipelineDefinitionRow],
    _name: &str,
    _project: Option<Uuid>,
) -> Result<Option<Value>, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline resolution is unavailable",
    ))
}

pub fn discover(
    _rows: &[PipelineDefinitionRow],
    _project: Option<Uuid>,
) -> Vec<DiscoveredPipeline> {
    Vec::new()
}
