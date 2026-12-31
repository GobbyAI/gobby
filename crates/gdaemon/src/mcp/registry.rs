//! Storage for external MCP server configuration.

use std::fmt;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

pub mod import;
pub(super) mod inventory;
pub mod lifecycle;
pub(crate) mod management;
pub mod output_repair;
pub mod spec;
pub mod template_list;
pub mod templates;
pub mod write;

const SERVER_COLUMNS: &str = "id, project_id, name, transport, url, command, args, env, headers,
    enabled, description, requires_oauth, oauth_provider, connect_timeout, template_id,
    template_values, runtime_hook";

/// Persisted server configuration. Secret references are resolved only for connections.
#[derive(Clone)]
pub struct ServerRow {
    pub id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Option<Value>,
    pub env: Option<Value>,
    pub headers: Option<Value>,
    pub enabled: bool,
    pub description: Option<String>,
    pub requires_oauth: bool,
    pub oauth_provider: Option<String>,
    pub connect_timeout: Option<f64>,
    pub template_id: Option<Uuid>,
    pub template_values: Option<Value>,
    pub runtime_hook: Option<String>,
}

impl fmt::Debug for ServerRow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerRow")
            .field("id", &self.id)
            .field("project_id", &self.project_id)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Read an explicit server UUID visible from the trusted caller project.
pub async fn get_by_id(pool: &Pool, project: Uuid, id: Uuid) -> Result<Option<ServerRow>> {
    let statement = format!(
        "SELECT {SERVER_COLUMNS} FROM mcp_servers
         WHERE id = $3 AND project_id IN ($1, $2::text::uuid)"
    );
    pool.get()
        .await?
        .query_opt(&statement, &[&project, &GLOBAL_PROJECT_ID, &id])
        .await
        .context("read MCP server by UUID")?
        .map(decode_server)
        .transpose()
}

/// Read guidance only from an enabled server still visible under the same name.
pub(super) async fn cached_input_schema(
    pool: &Pool,
    project: Uuid,
    server_id: Uuid,
    server_name: &str,
    tool: &str,
) -> Result<Option<Value>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT tools.input_schema FROM tools
             JOIN mcp_servers ON mcp_servers.id = tools.mcp_server_id
             WHERE mcp_servers.id = $1 AND tools.name = $2
               AND mcp_servers.project_id IN ($3, $4::text::uuid)
               AND mcp_servers.name = $5 AND mcp_servers.enabled",
            &[
                &server_id,
                &tool,
                &project,
                &GLOBAL_PROJECT_ID,
                &server_name,
            ],
        )
        .await
        .context("read cached MCP tool input schema")?;
    Ok(row.map(|tool| tool.try_get(0)).transpose()?.flatten())
}

/// Resolve a name within the trusted caller project, including disabled project rows.
pub async fn resolve(pool: &Pool, project: Uuid, name: &str) -> Result<Option<ServerRow>> {
    let name = name.to_lowercase();
    let statement = format!(
        "SELECT {SERVER_COLUMNS} FROM mcp_servers
         WHERE name = $3 AND project_id IN ($1, $2::text::uuid)
         ORDER BY (project_id = $1) DESC LIMIT 1"
    );
    pool.get()
        .await?
        .query_opt(&statement, &[&project, &GLOBAL_PROJECT_ID, &name])
        .await
        .context("resolve MCP server name")?
        .map(decode_server)
        .transpose()
}

/// List effective servers by name, applying the enabled filter after project shadowing.
pub async fn list_runtime(
    pool: &Pool,
    project: Uuid,
    enabled_only: bool,
) -> Result<Vec<ServerRow>> {
    let statement = format!(
        "SELECT {SERVER_COLUMNS} FROM (
             SELECT DISTINCT ON (name) {SERVER_COLUMNS}
             FROM mcp_servers WHERE project_id IN ($1, $2::text::uuid)
             ORDER BY name, (project_id = $1) DESC
         ) AS effective
         WHERE NOT $3 OR enabled IS TRUE ORDER BY name COLLATE \"C\""
    );
    pool.get()
        .await?
        .query(&statement, &[&project, &GLOBAL_PROJECT_ID, &enabled_only])
        .await
        .context("list effective MCP servers")?
        .into_iter()
        .map(decode_server)
        .collect()
}

fn decode_server(row: Row) -> Result<ServerRow> {
    Ok(ServerRow {
        id: row.try_get("id")?,
        project_id: row.try_get("project_id")?,
        name: row.try_get("name")?,
        transport: row.try_get("transport")?,
        url: row.try_get("url")?,
        command: row.try_get("command")?,
        args: row.try_get("args")?,
        env: row.try_get("env")?,
        headers: row.try_get("headers")?,
        enabled: row.try_get::<_, Option<bool>>("enabled")?.unwrap_or(false),
        description: row.try_get("description")?,
        requires_oauth: row
            .try_get::<_, Option<bool>>("requires_oauth")?
            .unwrap_or(false),
        oauth_provider: row.try_get("oauth_provider")?,
        connect_timeout: row.try_get("connect_timeout")?,
        template_id: row.try_get("template_id")?,
        template_values: row.try_get("template_values")?,
        runtime_hook: row.try_get("runtime_hook")?,
    })
}

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;
