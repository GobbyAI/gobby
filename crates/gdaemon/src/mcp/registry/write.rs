//! Transactional external MCP registry mutations.

use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, bail};
use gobby_core::embedding_generation::{EmbeddingGenerationState, ProjectionSourceKind};
use gobby_core::postgres_pool::Transaction;
use gobby_runtime::validation::validate_endpoint_url;
use serde_json::Value;
use uuid::Uuid;

use super::ServerRow;

pub struct CachedTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// Insert a storage-ready configuration. Env and headers carry protected references.
pub async fn create(transaction: &Transaction<'_>, server: &ServerRow) -> Result<bool> {
    write_config(
        transaction,
        "INSERT INTO mcp_servers (
             id, project_id, name, transport, url, command, args, env, headers, enabled,
             description, requires_oauth, oauth_provider, connect_timeout, template_id,
             template_values, runtime_hook
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         ON CONFLICT (name, project_id) DO NOTHING",
        server,
    )
    .await
}

/// Replace a storage-ready configuration only if the exact identity remains current.
pub async fn update(transaction: &Transaction<'_>, server: &ServerRow) -> Result<bool> {
    if !lock_exact(transaction, server.project_id, &server.name, server.id).await? {
        return Ok(false);
    }
    write_config(
        transaction,
        "UPDATE mcp_servers SET transport = $4, url = $5, command = $6, args = $7,
             env = $8, headers = $9, enabled = $10, description = $11, requires_oauth = $12,
             oauth_provider = $13, connect_timeout = $14, template_id = $15,
             template_values = $16, runtime_hook = $17, updated_at = now()
         WHERE id = $1 AND project_id = $2 AND name = $3",
        server,
    )
    .await
}

/// Remove the exact configuration and journal its cached tools as tombstones.
pub async fn remove(
    transaction: &Transaction<'_>,
    journal: &EmbeddingGenerationState,
    project: Uuid,
    name: &str,
    expected_id: Uuid,
) -> Result<bool> {
    if !lock_exact(transaction, project, name, expected_id).await? {
        return Ok(false);
    }
    delete_tools(transaction, journal, expected_id).await?;
    let removed = transaction
        .execute("DELETE FROM mcp_servers WHERE id = $1", &[&expected_id])
        .await
        .context("remove MCP server")?;
    Ok(removed == 1)
}

/// Replace the cached executable tool names for one server and journal each change.
pub async fn replace_tools(
    transaction: &Transaction<'_>,
    journal: &EmbeddingGenerationState,
    server: Uuid,
    tools: &[CachedTool],
) -> Result<usize> {
    if transaction
        .query_opt(
            "SELECT id FROM mcp_servers WHERE id = $1 FOR UPDATE",
            &[&server],
        )
        .await
        .context("lock MCP server for tool replacement")?
        .is_none()
    {
        return Ok(0);
    }
    delete_tools(transaction, journal, server).await?;
    let mut seen = HashSet::new();
    for tool in tools {
        let name = tool.name.trim();
        if name.is_empty() || !seen.insert(name.to_lowercase()) {
            continue;
        }
        let id = Uuid::new_v4();
        transaction
            .execute(
                "INSERT INTO tools (id, mcp_server_id, name, description, input_schema)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&id, &server, &name, &tool.description, &tool.input_schema],
            )
            .await
            .context("cache external MCP tool")?;
        journal
            .append_change(
                transaction,
                ProjectionSourceKind::Tool,
                &id.to_string(),
                false,
            )
            .await?;
    }
    Ok(seen.len())
}

async fn lock_exact(
    transaction: &Transaction<'_>,
    project: Uuid,
    name: &str,
    id: Uuid,
) -> Result<bool> {
    Ok(transaction
        .query_opt(
            "SELECT id FROM mcp_servers WHERE project_id = $1 AND name = $2 AND id = $3 FOR UPDATE",
            &[&project, &name.to_lowercase(), &id],
        )
        .await
        .context("lock exact MCP server identity")?
        .is_some())
}

async fn delete_tools(
    transaction: &Transaction<'_>,
    journal: &EmbeddingGenerationState,
    server: Uuid,
) -> Result<()> {
    let removed = transaction
        .query(
            "DELETE FROM tools WHERE mcp_server_id = $1 RETURNING id",
            &[&server],
        )
        .await
        .context("delete cached MCP tools")?;
    for row in removed {
        let id: Uuid = row.try_get("id")?;
        journal
            .append_change(
                transaction,
                ProjectionSourceKind::Tool,
                &id.to_string(),
                true,
            )
            .await?;
    }
    Ok(())
}

async fn write_config(
    transaction: &Transaction<'_>,
    statement: &str,
    server: &ServerRow,
) -> Result<bool> {
    let url = validated_url(server)?;
    let provider = if server.requires_oauth {
        server.oauth_provider.as_deref()
    } else {
        None
    };
    let written = transaction
        .execute(
            statement,
            &[
                &server.id,
                &server.project_id,
                &server.name.to_lowercase(),
                &server.transport,
                &url,
                &server.command,
                &server.args,
                &server.env,
                &server.headers,
                &server.enabled,
                &server.description,
                &server.requires_oauth,
                &provider,
                &server.connect_timeout,
                &server.template_id,
                &server.template_values,
                &server.runtime_hook,
            ],
        )
        .await
        .context("write MCP server configuration")?;
    Ok(written == 1)
}

pub(super) fn validate_transport(transport: &str) -> Result<()> {
    if !matches!(transport, "stdio" | "http" | "sse") {
        bail!("unsupported MCP transport; supported transports are stdio, http and sse");
    }
    Ok(())
}

pub(super) fn validated_url(server: &ServerRow) -> Result<Option<String>> {
    let url = match server.transport.as_str() {
        "http" | "sse" => {
            let raw = server
                .url
                .as_deref()
                .context("MCP transport requires a URL")?;
            Some(validate_endpoint_url(raw, "MCP transport URL").map_err(|error| anyhow!(error))?)
        }
        "stdio" => {
            if server.requires_oauth {
                bail!("OAuth requires an HTTP or SSE transport");
            }
            if server.command.as_deref().is_none_or(str::is_empty) {
                bail!("stdio transport requires a command");
            }
            server.url.clone()
        }
        _ => bail!("unsupported MCP transport; supported transports are stdio, http and sse"),
    };
    if server.connect_timeout.is_some_and(|timeout| timeout <= 0.0) {
        bail!("connect_timeout must be a positive number");
    }
    Ok(url)
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
