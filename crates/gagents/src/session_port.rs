//! Transaction-scoped access to agent-owned rows for the sessions family.

use gobby_core::{
    deployment::resolve_user_path,
    postgres_pool::{Pool, RowError, Transaction, TransactionError},
};
use std::{collections::HashMap, path::Path, time::SystemTime};
use uuid::Uuid;

/// Which relationship to a session a run must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLink {
    Parent,
    Child,
    Claimed,
    Any,
}

/// A batch of run or session IDs, or every pending/running run.
#[derive(Debug, Clone, Copy)]
pub enum RunSelector<'a> {
    RunIds(&'a [Uuid]),
    SessionIds { ids: &'a [Uuid], link: SessionLink },
    Active,
}

/// Agent-owned fields used by session lookups, lineage and reference checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub parent_session_id: Uuid,
    pub child_session_id: Option<Uuid>,
    pub claimed_session_id: Option<Uuid>,
    pub status: String,
    pub task_id: Option<Uuid>,
    pub worktree_id: Option<Uuid>,
    pub clone_id: Option<Uuid>,
    pub created_at: SystemTime,
}

/// Read the selected runs within the caller's transaction. Session consumers apply
/// their own status predicates to the unfiltered session-link selectors.
pub async fn run_rows(
    tx: &Transaction<'_>,
    selector: RunSelector<'_>,
) -> Result<Vec<RunRow>, TransactionError> {
    const COLUMNS: &str = "SELECT id, machine_id, parent_session_id, child_session_id, claimed_session_id, status, task_id, worktree_id, clone_id, created_at FROM agent_runs WHERE ";
    let rows = match selector {
        RunSelector::RunIds(ids) => tx.query(&format!("{COLUMNS}id = ANY($1)"), &[&ids]).await?,
        RunSelector::SessionIds { ids, link } => {
            let predicate = match link {
                SessionLink::Parent => "parent_session_id = ANY($1)",
                SessionLink::Child => "child_session_id = ANY($1)",
                SessionLink::Claimed => "claimed_session_id = ANY($1)",
                SessionLink::Any => {
                    "parent_session_id = ANY($1) OR child_session_id = ANY($1) OR claimed_session_id = ANY($1)"
                }
            };
            tx.query(&format!("{COLUMNS}{predicate}"), &[&ids]).await?
        }
        RunSelector::Active => {
            tx.query(&format!("{COLUMNS}status IN ('pending', 'running')"), &[])
                .await?
        }
    };
    Ok(rows
        .iter()
        .map(|row| -> Result<RunRow, RowError> {
            Ok(RunRow {
                id: row.try_get(0)?,
                machine_id: row.try_get(1)?,
                parent_session_id: row.try_get(2)?,
                child_session_id: row.try_get(3)?,
                claimed_session_id: row.try_get(4)?,
                status: row.try_get(5)?,
                task_id: row.try_get(6)?,
                worktree_id: row.try_get(7)?,
                clone_id: row.try_get(8)?,
                created_at: row.try_get(9)?,
            })
        })
        .collect::<Result<Vec<_>, RowError>>()?)
}

/// Move the agent-owned run links in the caller's clear transaction. The sessions
/// and terminals owners move their own links before the caller commits.
/// The two updates follow `.gobby/plans/apply-agent-definition.md:1389-1397`.
pub async fn move_run_lineage(
    tx: &Transaction<'_>,
    session_ids: &[Uuid],
    successor_id: Uuid,
) -> Result<Vec<Uuid>, TransactionError> {
    let parents = tx.query(
        "UPDATE agent_runs SET parent_session_id = $2 WHERE parent_session_id = ANY($1) RETURNING id",
        &[&session_ids, &successor_id],
    ).await?;
    let children = tx.query(
        "UPDATE agent_runs SET child_session_id = $2 WHERE child_session_id = ANY($1) AND status IN ('pending', 'running') RETURNING id",
        &[&session_ids, &successor_id],
    ).await?;
    let mut moved = parents
        .iter()
        .chain(&children)
        .map(|row| row.try_get::<_, Uuid>(0).map_err(RowError::from))
        .collect::<Result<Vec<_>, _>>()?;
    moved.sort_unstable();
    moved.dedup();
    Ok(moved)
}

/// Return the deepest resolved worktree containing the workspace on the caller's
/// validated local machine. Like Python's list_worktrees, this includes every
/// status, newest first; the first row for a resolved root wins.
pub async fn containing_worktree_id(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    project_id: Uuid,
    workspace_path: &str,
) -> Result<Option<Uuid>, TransactionError> {
    if workspace_path.is_empty() {
        return Ok(None);
    }
    let rows = tx.query(
        "SELECT id, worktree_path FROM worktrees WHERE machine_id = $1 AND project_id = $2 ORDER BY created_at DESC",
        &[&machine_id, &project_id],
    ).await?;
    let paths = rows
        .iter()
        .map(|row| -> Result<(Uuid, String), RowError> { Ok((row.try_get(0)?, row.try_get(1)?)) })
        .collect::<Result<Vec<_>, _>>()?;
    let workspace_path = workspace_path.to_owned();
    // Both stored roots and the workspace resolve on the local filesystem, so
    // keep this work off the async executor.
    let task = tokio::task::spawn_blocking(move || {
        let mut roots = HashMap::new();
        for (id, path) in paths {
            if !path.is_empty() {
                roots
                    .entry(resolve_user_path(Path::new(&path)))
                    .or_insert(id);
            }
        }
        let workspace = resolve_user_path(Path::new(&workspace_path));
        workspace
            .ancestors()
            .find_map(|root| roots.get(root).copied())
    });
    Ok(match task.await {
        Ok(binding) => binding,
        Err(error) => match error.try_into_panic() {
            Ok(payload) => std::panic::resume_unwind(payload),
            // A queued blocking task is cancelled only on runtime shutdown,
            // when this awaiting future is also being dropped.
            Err(_) => unreachable!("worktree resolution worker cancelled"),
        },
    })
}

/// Why an agent-run lookup could not answer. Carries no storage text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupFailure {
    Storage,
    Pool,
}

/// The agent run recovered for a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredAgentRun {
    pub id: Uuid,
    pub workflow_name: Option<String>,
    pub agent_name: Option<String>,
    pub prompt: Option<String>,
}

/// The answer of an agent-run lookup. Only `ConfirmedAbsent` clears a stored spawned flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentRunLookup {
    Found(RecoveredAgentRun),
    ConfirmedAbsent,
    Unavailable(LookupFailure),
}

/// The hinted run, only when it is bound to the session on this machine.
const HINTED_RUN: &str = "SELECT id, workflow_name, agent_name, prompt FROM agent_runs
     WHERE id = $1 AND machine_id = $2 AND (child_session_id = $3 OR claimed_session_id = $3)";

/// Python's session-link read (`hooks/session_activation.py:422-431`), confined to this machine.
const LINKED_RUN: &str = "SELECT id, workflow_name, agent_name, prompt FROM agent_runs
     WHERE machine_id = $1 AND (child_session_id = $2 OR claimed_session_id = $2)
     ORDER BY updated_at DESC, created_at DESC LIMIT 1";

fn recovered(row: &tokio_postgres::Row) -> Result<RecoveredAgentRun, TransactionError> {
    Ok(RecoveredAgentRun {
        id: row.try_get(0)?,
        workflow_name: row.try_get(1)?,
        agent_name: row.try_get(2)?,
        prompt: row.try_get(3)?,
    })
}

/// Finds the agent run of `session_id` on `machine_id`, as its child or claimed session.
///
/// A hint names a candidate run; a hint with no such run bound to the session on that machine
/// falls through to the session-link read. `ConfirmedAbsent` means that read succeeded and
/// found no run. A failed read is `Unavailable`, never a miss.
pub async fn recover_agent_run(
    pool: &Pool,
    machine_id: Uuid,
    session_id: Uuid,
    run_id_hint: Option<Uuid>,
) -> AgentRunLookup {
    let found = pool
        .transaction(None, async |tx| {
            if let Some(hint) = run_id_hint {
                let rows = tx
                    .query(HINTED_RUN, &[&hint, &machine_id, &session_id])
                    .await?;
                if let Some(row) = rows.first() {
                    return recovered(row).map(Some);
                }
            }
            let rows = tx.query(LINKED_RUN, &[&machine_id, &session_id]).await?;
            rows.first().map(recovered).transpose()
        })
        .await;
    match found {
        Ok(Some(run)) => AgentRunLookup::Found(run),
        Ok(None) => AgentRunLookup::ConfirmedAbsent,
        Err(TransactionError::Pool(_)) => AgentRunLookup::Unavailable(LookupFailure::Pool),
        Err(_) => AgentRunLookup::Unavailable(LookupFailure::Storage),
    }
}
