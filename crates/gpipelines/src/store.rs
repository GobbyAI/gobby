//! Pipeline definition rows and storage operations.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefinitionSource {
    Installed,
    Custom,
    Project,
}

#[derive(Debug, PartialEq)]
pub struct PipelineDefinitionRow {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub enabled_pinned: bool,
    pub version: String,
    pub definition_json: Value,
    pub canvas_json: Option<Value>,
    pub source: DefinitionSource,
    pub tags: Option<Vec<String>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

pub struct CreateDefinition {
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub version: String,
    pub definition_json: Value,
    pub canvas_json: Option<Value>,
    pub source: DefinitionSource,
    pub tags: Option<Vec<String>>,
}

#[derive(Default)]
pub struct ListDefinitions<'a> {
    pub project_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub include_deleted: bool,
    pub tag: Option<&'a str>,
}

pub struct PipelineStore;

impl PipelineStore {
    pub fn new(_pool: Pool) -> Self {
        Self
    }

    pub async fn create(
        &self,
        _input: CreateDefinition,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Pipeline definition writes are unavailable",
        ))
    }

    pub async fn get(
        &self,
        _id: Uuid,
        _include_deleted: bool,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Missing,
            "Pipeline definition not found",
        ))
    }

    pub async fn get_by_name(
        &self,
        _name: &str,
        _project_id: Option<Uuid>,
        _include_deleted: bool,
    ) -> Result<Option<PipelineDefinitionRow>, DomainError> {
        Ok(None)
    }

    pub async fn list(
        &self,
        _filters: ListDefinitions<'_>,
    ) -> Result<Vec<PipelineDefinitionRow>, DomainError> {
        Ok(Vec::new())
    }
}
