//! Changes to existing pipeline definitions.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use uuid::Uuid;

use super::{PipelineDefinitionRow, PipelineStore};

#[derive(Default)]
pub struct DefinitionPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub version: Option<String>,
    pub definition_json: Option<Value>,
    pub canvas_json: Option<Option<Value>>,
    pub tags: Option<Option<Vec<String>>>,
}

impl PipelineStore {
    pub async fn update(
        &self,
        _id: Uuid,
        _patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn update_from_sync(
        &self,
        _id: Uuid,
        _patch: DefinitionPatch,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn toggle_enabled(&self, _id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn delete(&self, _id: Uuid) -> Result<bool, DomainError> {
        Ok(false)
    }

    pub async fn restore(&self, _id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn move_to_project(
        &self,
        _id: Uuid,
        _project: Uuid,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn move_to_global(&self, _id: Uuid) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }

    pub async fn duplicate(
        &self,
        _id: Uuid,
        _name: String,
    ) -> Result<PipelineDefinitionRow, DomainError> {
        Err(unavailable())
    }
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline definition mutations are unavailable",
    )
}
