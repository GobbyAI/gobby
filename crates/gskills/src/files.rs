//! Scoped skill companion projections and writes.

use gobby_core::domain_error::DomainError;
use serde_json::Value;
use uuid::Uuid;

use crate::registry::Registry;

#[derive(Debug, Default)]
pub struct FileQuery<'a> {
    pub path_prefix: Option<&'a str>,
    pub after_path: Option<&'a str>,
    pub file_type: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub struct FileSnapshot {
    pub content: String,
    pub manifest: Value,
    pub references: Value,
}

impl Registry {
    pub async fn file_snapshot(
        &self,
        _project: Option<Uuid>,
        _skill_id: Uuid,
    ) -> Result<Option<FileSnapshot>, DomainError> {
        Ok(None)
    }

    pub async fn file_page(
        &self,
        _project: Option<Uuid>,
        _skill_id: Uuid,
        _query: FileQuery<'_>,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }

    pub async fn write_file(
        &self,
        _project: Option<Uuid>,
        _skill_id: Uuid,
        _path: &str,
        _content: &str,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }
}
