//! Transactional external MCP registry mutations.

use anyhow::Result;
use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

use super::ServerRow;

pub struct CachedTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

pub async fn create(_transaction: &Transaction<'_>, _server: &ServerRow) -> Result<bool> {
    Ok(false)
}

pub async fn update(_transaction: &Transaction<'_>, _server: &ServerRow) -> Result<bool> {
    Ok(false)
}

pub async fn remove(
    _transaction: &Transaction<'_>,
    _journal: &EmbeddingGenerationState,
    _project: Uuid,
    _name: &str,
) -> Result<bool> {
    Ok(false)
}

pub async fn replace_tools(
    _transaction: &Transaction<'_>,
    _journal: &EmbeddingGenerationState,
    _server: Uuid,
    _tools: &[CachedTool],
) -> Result<usize> {
    Ok(0)
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
