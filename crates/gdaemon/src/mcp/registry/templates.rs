//! Template-instance operations for the external MCP registry.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_runtime::secrets::SecretStore;
use gobby_templates::sync::mcp_templates::{
    McpTemplateRefreshReport, expand_installed_template, refresh_native_registry_instances,
};

use super::ServerRow;

/// Populate a server row from its admitted template and caller-provided values.
pub async fn expand_instance(
    transaction: &Transaction<'_>,
    server: &mut ServerRow,
    values: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let template_id = server.template_id.context("MCP template ID is required")?;
    let expanded = expand_installed_template(transaction, template_id, server.project_id, values)
        .await
        .map_err(|error| anyhow!(error))?;
    let config = expanded.config;
    super::write::validate_transport(&config.transport)?;
    server.transport = config.transport;
    server.url = config.url;
    server.command = config.command;
    server.args = Some(serde_json::to_value(config.args)?);
    server.env = Some(serde_json::to_value(config.env)?);
    server.headers = Some(serde_json::to_value(config.headers)?);
    server.connect_timeout = Some(config.connect_timeout);
    server.runtime_hook = config.runtime_hook;
    server.template_values = Some(serde_json::to_value(expanded.values)?);
    if server.description.is_none() {
        server.description = Some(expanded.description);
    }
    Ok(expanded.missing_secrets)
}

/// Reconcile installed template instances after startup template publication.
pub async fn reconcile_startup(pool: &Pool, secrets: &SecretStore) -> McpTemplateRefreshReport {
    let report = refresh_native_registry_instances(pool, secrets).await;
    if report.scan_error.is_some() {
        tracing::warn!("could not scan MCP template instances at startup");
    }
    for id in report.errors.keys() {
        tracing::warn!(server_id = %id, "could not refresh MCP template instance at startup");
    }
    report
}

#[cfg(test)]
mod tests;
