//! Caller-scoped resolution for the MCP reads: the project filter, task references and
//! session references, as Python resolves them against its project context.

use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use tokio_postgres::Client;
use uuid::Uuid;

use super::{Arguments, raised};
use crate::detail::resolve_mcp_task_reference;

/// The caller's project. An empty one is none.
pub(super) fn context_project(context: &ToolContext) -> Option<&str> {
    context
        .project_id
        .as_deref()
        .filter(|project| !project.is_empty())
}

/// `resolve_project_filter_standalone` (`tasks/_context.py:254-281`): the named project, else
/// every project (`None`) when `all_projects`, else the caller's. The inner error is
/// Python's `str(exc)`.
pub(super) async fn project_filter<R>(
    client: &Client,
    context: &ToolContext,
    arguments: &Arguments<R>,
) -> Result<Result<Option<String>, String>, ToolError> {
    if let Some(reference) = arguments.str("project").filter(|text| !text.is_empty()) {
        return Ok(match project_by_ref(client, reference).await? {
            Some(id) => Ok(Some(id)),
            None => Err(format!("Project not found: {reference}")),
        });
    }
    if arguments.bool("all_projects").unwrap_or(false) {
        return Ok(Ok(None));
    }
    Ok(Ok(context_project(context).map(str::to_owned)))
}

/// `LocalProjectManager.resolve_ref` (`storage/projects.py:614-619`): an active project by
/// id, then by name.
pub(super) async fn project_by_ref(
    client: &Client,
    reference: &str,
) -> Result<Option<String>, ToolError> {
    let id = Uuid::parse_str(reference).ok();
    let row = client
        .query_opt(
            "SELECT id::text FROM projects
             WHERE deleted_at IS NULL AND (id = $1 OR name = $2)
             ORDER BY (id = $1) IS TRUE DESC LIMIT 1",
            &[&id, &reference],
        )
        .await
        .map_err(raised)?;
    row.map(|row| row.try_get(0)).transpose().map_err(raised)
}

/// `resolve_task_id_for_mcp` (`tasks/_resolution.py:12-55`): without a project the
/// reference resolves in the caller's. The inner error is Python's `str(exc)`.
pub(super) async fn task_id(
    client: &Client,
    context: &ToolContext,
    reference: &str,
    project: Option<&str>,
) -> Result<Result<String, String>, ToolError> {
    resolve_mcp_task_reference(client, reference, project.or(context_project(context)))
        .await
        .map_err(raised)
}

/// The resolved `parent_task_id` argument. An absent or empty one is no filter.
pub(super) async fn parent_id<R>(
    client: &Client,
    context: &ToolContext,
    arguments: &Arguments<R>,
    project: Option<&str>,
) -> Result<Result<Option<String>, String>, ToolError> {
    match arguments
        .str("parent_task_id")
        .filter(|text| !text.is_empty())
    {
        None => Ok(Ok(None)),
        Some(reference) => Ok(task_id(client, context, reference, project)
            .await?
            .map(Some)),
    }
}

/// `RegistryContext.resolve_session_id` (`tasks/_context.py:200-213`). A failing query is
/// raised; every other refusal is Python's `ValueError` text.
pub(super) async fn session_id(
    client: &Client,
    context: &ToolContext,
    reference: &str,
) -> Result<Result<String, String>, ToolError> {
    match resolve_reference(client, reference, context_project(context)).await {
        Ok(id) => Ok(Ok(id)),
        Err(SessionRefError::Query(error)) => Err(raised(error)),
        Err(refusal) => Ok(Err(refusal.to_string())),
    }
}
