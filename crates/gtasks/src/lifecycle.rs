//! Foreign-task admission: the descendant branch of Python's `resolve_lifecycle_task`
//! (src/gobby/tasks/lifecycle_access.py:92-158). `review_task_memories` is its one user
//! (memory_review.py:184): Python's evidence tools and close refuse another project's task
//! whoever owns it (ruling COORD-26943-R1), so they do not call this.
//!
//! A task of another project is admitted when the caller's stored project is the one its
//! claims name, the caller is stored on this machine, the task's project has a session on this
//! machine, and one of the task's closing, claiming, creating or delegating sessions is on this
//! machine and descends from the caller. Identity and lineage come only from stored rows.
//! Python's coordinator branch is not ported (operator ruling). Admission never authorizes a
//! claim.

use tokio_postgres::{Client, Error};
use uuid::Uuid;

use crate::lineage::is_ancestor_with;
use crate::refs::resolve_mcp_task_reference;

/// The calling session, the project its verified claims name, and this daemon's machine.
#[derive(Clone, Copy, Debug)]
pub struct Caller {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
}

/// `LocalProjectManager.resolve_ref` (`storage/projects.py:614-619`): an active project by
/// id, then by name.
pub(crate) async fn project_by_ref(
    client: &Client,
    reference: &str,
) -> Result<Option<String>, Error> {
    let id = Uuid::parse_str(reference).ok();
    let row = client
        .query_opt(
            "SELECT id::text FROM projects
             WHERE deleted_at IS NULL AND (id = $1 OR name = $2)
             ORDER BY (id = $1) IS TRUE DESC LIMIT 1",
            &[&id, &reference],
        )
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// The task a `project#N` reference or a bare UUID names, in any project
/// (lifecycle_access.py:109-125). Other references stay in the caller's project. Naming a task
/// admits nobody to it: the user checks the task's project or calls [`admit_reference`].
pub async fn named_task(client: &Client, reference: &str) -> Result<Option<Uuid>, Error> {
    let Some((project, number)) = reference
        .rsplit_once('#')
        .filter(|(project, _)| !project.is_empty())
    else {
        return Ok(Uuid::parse_str(reference).ok());
    };
    if number.is_empty() || !number.chars().all(|digit| digit.is_ascii_digit()) {
        return Ok(None);
    }
    let Some(project) = project_by_ref(client, project).await? else {
        return Ok(None);
    };
    let task = resolve_mcp_task_reference(client, &format!("#{number}"), Some(&project)).await?;
    Ok(task.ok().and_then(|id| Uuid::parse_str(&id).ok()))
}

/// The foreign task `reference` names, when `caller` is admitted to it.
pub async fn admit_reference(
    client: &Client,
    reference: &str,
    caller: &Caller,
) -> Result<Option<Uuid>, Error> {
    let Some(task) = named_task(client, reference).await? else {
        return Ok(None);
    };
    // The caller's and the project's conditions, with each owner stored on this machine.
    let owners = client
        .query(
            "SELECT owner.id
             FROM tasks t
             JOIN sessions caller
               ON caller.id = $2 AND caller.project_id = $3 AND caller.machine_id = $4
             JOIN sessions owner
               ON owner.machine_id = $4
              AND owner.id IN (t.closed_in_session_id, t.claimed_by_session_id,
                               t.created_in_session_id, t.delegated_by_session_id)
             WHERE t.id = $1
               AND EXISTS (SELECT 1 FROM sessions local
                           WHERE local.project_id = t.project_id AND local.machine_id = $4)",
            &[&task, &caller.session, &caller.project, &caller.machine],
        )
        .await?;
    for owner in owners {
        let descends = is_ancestor_with(
            client,
            |client, statement, params| Box::pin(client.query(statement, params)),
            caller.session,
            owner.try_get(0)?,
        )
        .await?;
        if descends {
            return Ok(Some(task));
        }
    }
    Ok(None)
}
