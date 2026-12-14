//! Who may read a task's evidence history, and which task a reference names for that read
//! (`mcp_proxy/tools/tasks/_attestations.py:25-39`).

use std::borrow::Cow;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolError};
use gobby_core::session_ref::py_isdigit;
use tokio_postgres::Client;
use uuid::Uuid;

use super::raised;
use super::scope::project_by_ref;
use crate::detail::scoped_reference;

/// `_attestations.py::resolve`'s refusal for a caller without a verified project session.
const EVIDENCE_SESSION: &str = "task evidence requires an authenticated project session";
/// `CrossProjectTaskForbidden`'s text: the one answer for every task outside the caller's
/// project, missing or present, so a task-evidence read tells nothing about foreign tasks.
const FOREIGN_TASK: &str = "task_not_found";

/// The task a task-evidence read names, as its canonical id.
///
/// Only a verified Session or Agent caller reads, and only when the dispatched session and
/// project are the ones its claims name and its stored session belongs to that project; that
/// is decided before the reference is read. Local `#N`, `N` and dotted references resolve in
/// the caller's project with their own refusals, as does a reference qualified by the
/// caller's project name or id (`tasks/lifecycle_access.py:107-136`). A UUID or a reference
/// qualified by any other project names a foreign task, refused alike whether it exists and
/// whatever authority the caller holds there. The inner error is the public refusal.
pub(super) async fn evidence_task(
    client: &Client,
    context: &ToolContext,
    reference: &str,
) -> Result<Result<String, String>, ToolError> {
    let Some(project) = evidence_project(client, context).await? else {
        return Ok(Err(EVIDENCE_SESSION.to_owned()));
    };
    let local = match reference.rsplit_once('#') {
        Some((project_ref, number)) if !reference.starts_with('#') => {
            let target = project_by_ref(client, project_ref).await?;
            if target.as_deref() != Some(project.as_str()) {
                return Ok(Err(FOREIGN_TASK.to_owned()));
            }
            if !py_isdigit(number) {
                return Ok(Err(format!("Task {reference} not found")));
            }
            Cow::Owned(format!("#{number}"))
        }
        _ => Cow::Borrowed(reference),
    };
    if local.starts_with('#') || local.split('.').all(py_isdigit) {
        return scoped_reference(client, &local, &project)
            .await
            .map_err(raised);
    }
    let Ok(id) = Uuid::parse_str(&local) else {
        return Ok(Err(format!("Task {reference} not found")));
    };
    let row = client
        .query_opt(
            "SELECT id::text FROM tasks WHERE id = $1 AND project_id::text = $2",
            &[&id, &project],
        )
        .await
        .map_err(raised)?;
    match row {
        Some(row) => Ok(Ok(row.try_get(0).map_err(raised)?)),
        None => Ok(Err(FOREIGN_TASK.to_owned())),
    }
}

/// The verified caller's project, `None` when the call has no standing to read evidence.
async fn evidence_project(
    client: &Client,
    context: &ToolContext,
) -> Result<Option<String>, ToolError> {
    let (session, project) = match &context.caller {
        Some(
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            },
        ) => (session_id, project_id),
        _ => return Ok(None),
    };
    if context.session_id.as_ref() != Some(session) || context.project_id.as_ref() != Some(project)
    {
        return Ok(None);
    }
    let row = client
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id::text = $1",
            &[session],
        )
        .await
        .map_err(raised)?;
    let stored: Option<String> = match row {
        Some(row) => row.try_get(0).map_err(raised)?,
        None => None,
    };
    Ok(stored.filter(|stored| stored == project))
}

#[cfg(test)]
mod tests;
