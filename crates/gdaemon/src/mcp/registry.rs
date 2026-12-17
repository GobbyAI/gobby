//! Storage for external MCP server configuration.

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

pub struct ServerRow {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub env: Option<Value>,
}

pub async fn get_by_id(_pool: &Pool, _project: Uuid, _id: Uuid) -> Result<Option<ServerRow>> {
    Ok(None)
}

pub async fn resolve(_pool: &Pool, _project: Uuid, _name: &str) -> Result<Option<ServerRow>> {
    Ok(None)
}

pub async fn list_runtime(
    _pool: &Pool,
    _project: Uuid,
    _enabled_only: bool,
) -> Result<Vec<ServerRow>> {
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;
