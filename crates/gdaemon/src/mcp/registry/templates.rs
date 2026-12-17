//! Template-instance operations for the external MCP registry.

use std::collections::BTreeMap;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_runtime::secrets::SecretStore;
use gobby_templates::sync::mcp_templates::McpTemplateRefreshReport;

use super::ServerRow;

/// Populate a server row from its admitted template and caller-provided values.
pub async fn expand_instance(
    _transaction: &Transaction<'_>,
    _server: &mut ServerRow,
    _values: &BTreeMap<String, String>,
) -> Result<()> {
    Ok(())
}

/// Reconcile installed template instances after startup template publication.
pub async fn reconcile_startup(_pool: &Pool, _secrets: &SecretStore) -> McpTemplateRefreshReport {
    McpTemplateRefreshReport::default()
}

#[cfg(test)]
mod tests;
