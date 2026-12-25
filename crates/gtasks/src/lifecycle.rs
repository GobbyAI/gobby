//! Foreign-task admission: the descendant branch of Python's `resolve_lifecycle_task`
//! (src/gobby/tasks/lifecycle_access.py:92-158). Its users are `review_task_memories`
//! (memory_review.py:184) and `set_landing_freeze` (_landing.py:58), which also requires the
//! caller's own claim. Python's evidence tools and close refuse another project's task whoever
//! owns it (ruling COORD-26943-R1), so they do not call this.
//!
//! A task of another project is admitted when the caller's stored project is the one its
//! claims name, the caller is stored on this machine, the task's project has a session on this
//! machine, and one of the task's closing, claiming, creating or delegating sessions is on this
//! machine and descends from the caller. Identity and lineage come only from stored rows.
//! Python's coordinator branch is not ported (operator ruling). Admission never authorizes a
//! claim.

use gobby_core::session_ref::py_isdigit;
use tokio_postgres::{Client, Error};
use uuid::Uuid;

use crate::lineage::is_ancestor_with;
use crate::refs::{is_scoped_reference, resolve_mcp_task_reference, scoped_reference};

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

/// A task a lifecycle tool may act on, and the session that claims it.
pub(crate) struct LifecycleTask {
    pub(crate) id: Uuid,
    pub(crate) claimed_by: Option<Uuid>,
}

/// `resolve_lifecycle_task`: the task `reference` names in the caller's project, or a foreign
/// one the caller is admitted to. The inner error is Python's text. A claim is not checked.
pub(crate) async fn resolve_lifecycle_task(
    client: &Client,
    reference: &str,
    caller: &Caller,
) -> Result<Result<LifecycleTask, String>, Error> {
    let not_found = || format!("Task {reference} not found");
    let mut project = caller.project.to_string();
    let mut local = reference.to_owned();
    if let Some((qualifier, number)) = reference.rsplit_once('#')
        && !reference.starts_with('#')
    {
        match project_by_ref(client, qualifier).await? {
            Some(named) if py_isdigit(number) => project = named,
            _ => return Ok(Err(not_found())),
        }
        local = format!("#{number}");
    }
    let id = if is_scoped_reference(&local) {
        match scoped_reference(client, &local, &project).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        }
    } else {
        local
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return Ok(Err(not_found()));
    };
    let Some(row) = client
        .query_opt(
            "SELECT project_id, claimed_by_session_id FROM tasks WHERE id = $1",
            &[&id],
        )
        .await?
    else {
        return Ok(Err(not_found()));
    };
    // By id, so admission judges the task resolved here.
    if row.try_get::<_, Option<Uuid>>(0)? != Some(caller.project)
        && admit_reference(client, &id.to_string(), caller)
            .await?
            .is_none()
    {
        return Ok(Err("task_not_found".to_owned()));
    }
    Ok(Ok(LifecycleTask {
        id,
        claimed_by: row.try_get(1)?,
    }))
}
