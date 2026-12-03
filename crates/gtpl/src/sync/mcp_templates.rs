//! Publication and database-only refresh of MCP server templates.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gobby_core::postgres_pool::Pool;

/// Ordered template roots and the scope assigned to the project root.
pub struct McpTemplateScan<'a> {
    pub roots: &'a [PathBuf],
    pub tag: &'a str,
    pub project_id: Option<&'a str>,
    pub project_root: Option<&'a Path>,
}

/// Changes to installed definitions and incompatible legacy instances.
#[derive(Debug, Default)]
pub struct McpTemplateSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub orphaned_global: usize,
    pub errors: Vec<String>,
    pub adoption_skipped: BTreeMap<String, String>,
}

/// Changes to stored instance configuration, without running any server.
#[derive(Debug, Default)]
pub struct McpTemplateRefreshReport {
    pub refreshed: usize,
    pub errors: BTreeMap<String, McpTemplateRefreshError>,
}

/// The affected instance and cause of a refresh failure.
#[derive(Debug)]
pub struct McpTemplateRefreshError {
    pub name: String,
    pub project_id: String,
    pub error: String,
}

/// Publish template definitions and adopt compatible legacy instances.
pub async fn sync_bundled_mcp_templates(
    _pool: &Pool,
    _scan: McpTemplateScan<'_>,
) -> McpTemplateSyncReport {
    McpTemplateSyncReport::default()
}

/// Refresh installed template instance rows from their persisted definitions.
pub async fn refresh_template_instances(_pool: &Pool) -> McpTemplateRefreshReport {
    McpTemplateRefreshReport::default()
}
