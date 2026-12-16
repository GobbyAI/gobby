//! Task delete with its post-commit closure intent
//! (src/gobby/storage/tasks/_lifecycle.py:403-554). Update lives in [`super::update`] and is
//! re-exported here for existing callers.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::claims::{
    ClaimAuthorityRefusal, ClaimedTransition, release_projection, require_claim_authority_locked,
};
use super::{WriteError, column};
use crate::close::{CloseRefusal, close_vacated_parent};
use crate::closure::ClosureEvaluator;

pub use super::update::{TaskPatch, Updated, update_task, update_task_with_close};

/// A failure of the primary write or of the walk after the write committed.
#[derive(Debug)]
pub enum WriteWithCloseError {
    Write(WriteError),
    AfterCommit(CloseRefusal),
}

impl fmt::Display for WriteWithCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write(error) => error.fmt(f),
            Self::AfterCommit(error) => write!(f, "ancestor close failed after commit: {error}"),
        }
    }
}

impl std::error::Error for WriteWithCloseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            Self::AfterCommit(error) => Some(error),
        }
    }
}

/// Delete the task, then evaluate the former parent when an open task was removed.
/// A walk failure leaves the deletion committed.
pub async fn delete_task_with_close(
    pool: &Pool,
    task_id: &str,
    mode: DeleteMode,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Deleted, WriteWithCloseError> {
    let deleted = delete_task(pool, task_id, mode)
        .await
        .map_err(WriteWithCloseError::Write)?;
    if let Some(parent_id) = &deleted.closure_intent {
        close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?;
    }
    Ok(deleted)
}

/// How delete treats children and blocking dependents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeleteMode {
    /// Delete children and blocking dependents recursively.
    pub cascade: bool,
    /// Remove blocking links and keep the dependents (ignored with `cascade`).
    pub unlink: bool,
}

/// A committed delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    /// False when the task did not exist; nothing was written.
    pub found: bool,
    /// The deleted origin's parent when the origin was open. Cascaded
    /// descendants never contribute one.
    pub closure_intent: Option<String>,
}

/// Delete `task_id` in one fenced transaction.
pub async fn delete_task(
    pool: &Pool,
    task_id: &str,
    mode: DeleteMode,
) -> Result<Deleted, WriteError> {
    pool.transaction(None, async |tx| delete_in(tx, task_id, mode, None).await)
        .await
}

/// The refusal of a delete that would remove a task outside the set it checked.
const GRAPH_CHANGED: &str = "The tasks this delete reaches changed while it ran; \
                             nothing was deleted. Retry the delete.";

/// The refusal of a delete whose deleted tasks gained a claim holder after it locked them.
const HOLDERS_CHANGED: &str = "The sessions holding claims on the tasks this delete removes \
                               changed while it ran; nothing was deleted. Retry the delete.";

/// What an authorized delete checked before it wrote: the tasks it may remove and the claim
/// holders it locked for their release.
struct Checked {
    tasks: HashSet<String>,
    holders: Vec<Uuid>,
}

/// [`delete_task`] inside the caller's transaction. With `checked`, a task the walk reaches
/// outside its set, or a claim holder outside its locked holders, refuses the whole delete.
async fn delete_in(
    tx: &Transaction<'_>,
    task_id: &str,
    mode: DeleteMode,
    checked: Option<&Checked>,
) -> Result<Deleted, WriteError> {
    let Some(origin) = tx
        .query_opt(
            "SELECT path_cache, parent_task_id::text, closed_at IS NULL FROM tasks
             WHERE id = $1::text::uuid",
            &[&task_id],
        )
        .await?
    else {
        return Ok(Deleted {
            found: false,
            closure_intent: None,
        });
    };
    // _lifecycle.py:456-462: only the open origin's parent can be left childless.
    let origin_path: String = column::<Option<String>>(&origin, 0)?.unwrap_or_default();
    let closure_intent = if column(&origin, 2)? {
        column(&origin, 1)?
    } else {
        None
    };
    let mut visited = HashSet::new();
    let walk = Walk {
        mode,
        origin_path: &origin_path,
        checked: checked.map(|checked| &checked.tasks),
    };
    // Only rows this transaction removed are released; a visited id whose row was already gone
    // releases nothing.
    let mut deleted = Vec::new();
    delete_one(tx, task_id.to_owned(), walk, &mut visited, &mut deleted).await?;
    let holders = claim_holders(tx, &deleted).await?;
    match checked {
        Some(checked)
            if holders
                .iter()
                .any(|holder| !checked.holders.contains(holder)) =>
        {
            return Err(WriteError::Invalid(HOLDERS_CHANGED.to_owned()));
        }
        Some(_) => {}
        None => lock_holders(tx, &holders).await?,
    }
    for holder in holders {
        release_projection(tx, holder, &deleted).await?;
    }
    Ok(Deleted {
        found: true,
        closure_intent,
    })
}

/// The sessions whose `claimed_tasks` list any of `tasks`. A delete releases each deleted task
/// from every such session, as a claim release does; Python's delete leaves the entries, which
/// then refuse the holder's edits and commits as live-attributed to a task that no longer exists
/// (a declared difference).
async fn claim_holders(tx: &Transaction<'_>, tasks: &[String]) -> Result<Vec<Uuid>, WriteError> {
    tx.query(
        "SELECT session_id FROM session_variables
         WHERE jsonb_typeof(variables -> 'claimed_tasks') = 'object'
           AND variables -> 'claimed_tasks' ?| $1::text[]",
        &[&tasks],
    )
    .await?
    .iter()
    .map(|row| column(row, 0))
    .collect()
}

/// Hold `holders`' variables for their release in release_task_claim's order: the task rows,
/// then the session-variable transfer lock, then the variable rows.
async fn lock_holders(tx: &Transaction<'_>, holders: &[Uuid]) -> Result<(), WriteError> {
    if holders.is_empty() {
        return Ok(());
    }
    tx.acquire_lock(&SessionVariableTransfer::new(holders.iter().copied()))
        .await?;
    // Python's handoff writers lock this row FOR UPDATE without the transfer lock
    // (src/gobby/sessions/handoff.py:491, 515, 679, 755, 800).
    tx.query(
        "SELECT 1 FROM session_variables WHERE session_id = ANY($1)
         ORDER BY session_id FOR UPDATE",
        &[&holders],
    )
    .await?;
    Ok(())
}

/// A delete by a caller through the MCP tool (`_lifecycle_delete.py:19-66`).
pub(crate) struct TaskDelete {
    pub project_id: Uuid,
    pub task_id: Uuid,
    /// The verified calling session; `None` for a call with no session.
    pub caller: Option<Uuid>,
    pub mode: DeleteMode,
    pub current_machine: Uuid,
}

/// How an authorized delete ended, with the named task's sequence number.
#[derive(Debug)]
pub(crate) struct DeleteOutcome {
    pub seq: Option<i32>,
    pub kind: DeleteOutcomeKind,
}

#[derive(Debug)]
pub(crate) enum DeleteOutcomeKind {
    Deleted,
    /// A task the delete would remove is claimed and the caller lacks authority over it.
    Refused {
        task: Uuid,
        seq: Option<i32>,
        refusal: ClaimAuthorityRefusal,
    },
    /// The cascade reaches a task outside the caller's project, named by the project's name.
    OutsideProject {
        project: String,
    },
    /// Python's `TaskHasChildrenError`, with its message.
    HasChildren(String),
    /// Python's `TaskHasDependentsError`, with its message.
    HasDependents(String),
}

/// Why an authorized delete rolled back.
enum DeleteRefusal {
    Write(WriteError),
    Stopped(DeleteOutcome),
}

impl From<WriteError> for DeleteRefusal {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<TransactionError> for DeleteRefusal {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

/// Delete `task_id` for `delete.caller` in one transaction, then evaluate the vacated parent.
///
/// Python checks the caller's authority over the named task only, then deletes node by node
/// (`_lifecycle_delete.py:36`, `_lifecycle.py:441-540`). Here every task the delete removes is
/// locked FOR UPDATE, must be in the caller's project, and must pass the named task's
/// authority rule before anything is written; one refusal rolls the whole delete back. The
/// parent the open origin left is evaluated after commit, and a walk failure leaves the delete
/// committed.
pub(crate) async fn delete_claimed(
    pool: &Pool,
    delete: &TaskDelete,
    evaluator: &dyn ClosureEvaluator,
) -> Result<DeleteOutcome, WriteWithCloseError> {
    let deleted = pool
        .transaction(None, async |tx| authorized_delete_in(tx, delete).await)
        .await;
    let (seq, deleted) = match deleted {
        Ok(deleted) => deleted,
        Err(DeleteRefusal::Stopped(outcome)) => return Ok(outcome),
        Err(DeleteRefusal::Write(error)) => return Err(WriteWithCloseError::Write(error)),
    };
    if let Some(parent_id) = &deleted.closure_intent {
        close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?;
    }
    Ok(DeleteOutcome {
        seq,
        kind: DeleteOutcomeKind::Deleted,
    })
}

async fn authorized_delete_in(
    tx: &Transaction<'_>,
    delete: &TaskDelete,
) -> Result<(Option<i32>, Deleted), DeleteRefusal> {
    // First, before any row: the authority check may hold session_variables SHARE.
    tx.acquire_lock(&ClaimedTransition).await?;
    let Some(origin) = tx
        .query_opt(
            "SELECT seq_num, path_cache FROM tasks
             WHERE id = $1 AND project_id = $2 FOR UPDATE",
            &[&delete.task_id, &delete.project_id],
        )
        .await?
    else {
        return Err(WriteError::NotFound(delete.task_id.to_string()).into());
    };
    let seq: Option<i32> = column(&origin, 0)?;
    let stopped = |kind| DeleteRefusal::Stopped(DeleteOutcome { seq, kind });
    let mut seqs = HashMap::from([(delete.task_id, seq)]);
    let mut members = vec![delete.task_id];
    if delete.mode.cascade {
        let origin_path: String = column::<Option<String>>(&origin, 1)?.unwrap_or_default();
        let mut locked = HashSet::from([delete.task_id]);
        // A walk read before its rows are locked can miss a task linked in meanwhile, so walk
        // again under the locks until the walk holds nothing new.
        let walked = loop {
            let walked = cascade_members(tx, delete.task_id, &origin_path).await?;
            let unlocked: Vec<Uuid> = walked.difference(&locked).copied().collect();
            if unlocked.is_empty() {
                break walked;
            }
            let rows = tx
                .query(
                    "SELECT id, project_id, seq_num FROM tasks
                     WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                    &[&unlocked],
                )
                .await?;
            for row in &rows {
                let id: Uuid = column(row, 0)?;
                if column::<Uuid>(row, 1)? != delete.project_id {
                    let project = tx
                        .query_opt(
                            "SELECT name FROM projects WHERE id = $1",
                            &[&delete.project_id],
                        )
                        .await?
                        .map(|row| column::<String>(&row, 0))
                        .transpose()?
                        .unwrap_or_else(|| delete.project_id.to_string());
                    return Err(stopped(DeleteOutcomeKind::OutsideProject { project }));
                }
                seqs.insert(id, column(row, 2)?);
                locked.insert(id);
            }
        };
        let mut others: Vec<Uuid> = walked
            .into_iter()
            .filter(|id| *id != delete.task_id)
            .collect();
        others.sort_unstable();
        members.extend(others);
    }
    let tasks: HashSet<String> = members.iter().map(Uuid::to_string).collect();
    // The grant read below may hold session_variables in SHARE mode, which a holder's variable
    // write waits on while it holds that holder's mutation lock. Every holder is therefore
    // locked first, in reopen_claimed's order, and the release takes no lock after the grant.
    let holders = claim_holders(tx, &tasks.iter().cloned().collect::<Vec<_>>()).await?;
    lock_holders(tx, &holders).await?;
    let checked_set = Checked { tasks, holders };
    for task in members {
        let checked = require_claim_authority_locked(
            tx,
            delete.project_id,
            task,
            delete.caller,
            delete.current_machine,
        )
        .await?;
        if let Err(refusal) = checked {
            return Err(stopped(DeleteOutcomeKind::Refused {
                task,
                seq: seqs.get(&task).copied().flatten(),
                refusal,
            }));
        }
    }
    // The delete walks again; it may remove only the tasks checked above. A path_cache change
    // on an unlocked ancestor could otherwise let it reach one that was never checked.
    match delete_in(
        tx,
        &delete.task_id.to_string(),
        delete.mode,
        Some(&checked_set),
    )
    .await
    {
        Ok(deleted) => Ok((seq, deleted)),
        Err(WriteError::HasChildren(message)) => {
            Err(stopped(DeleteOutcomeKind::HasChildren(message)))
        }
        Err(WriteError::HasDependents(message)) => {
            Err(stopped(DeleteOutcomeKind::HasDependents(message)))
        }
        Err(error) => Err(error.into()),
    }
}

/// The tasks a cascade from `origin` deletes, walked as [`delete_one`] walks them: children
/// recursively, and `blocks` dependents that are neither the origin nor its ancestor.
async fn cascade_members(
    tx: &Transaction<'_>,
    origin: Uuid,
    origin_path: &str,
) -> Result<HashSet<Uuid>, WriteError> {
    let mut members = HashSet::new();
    let mut pending = vec![origin];
    while let Some(task) = pending.pop() {
        if !members.insert(task) {
            continue;
        }
        for child in &tx
            .query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&task])
            .await?
        {
            pending.push(column(child, 0)?);
        }
        for dependent in &tx
            .query(
                "SELECT t.id, t.path_cache FROM tasks t
                 JOIN task_dependencies d ON d.task_id = t.id
                 WHERE d.depends_on = $1 AND d.dep_type = 'blocks'",
                &[&task],
            )
            .await?
        {
            let path: String = column::<Option<String>>(dependent, 1)?.unwrap_or_default();
            if !is_origin_or_ancestor(&path, origin_path) {
                pending.push(column(dependent, 0)?);
            }
        }
    }
    Ok(members)
}

/// _lifecycle.py:500-523: a dependent whose path is the origin's or a prefix of it.
fn is_origin_or_ancestor(path: &str, origin_path: &str) -> bool {
    !path.is_empty()
        && !origin_path.is_empty()
        && (path == origin_path || origin_path.starts_with(&format!("{path}.")))
}

type Step<'a> = Pin<Box<dyn Future<Output = Result<(), WriteError>> + Send + 'a>>;

/// What every node of one delete walk shares.
#[derive(Clone, Copy)]
struct Walk<'a> {
    mode: DeleteMode,
    origin_path: &'a str,
    /// The only tasks the walk may delete, when the caller checked a set.
    checked: Option<&'a HashSet<String>>,
}

/// One node of Python's recursive delete (src/gobby/storage/tasks/_lifecycle.py:441-540).
fn delete_one<'a>(
    tx: &'a Transaction<'_>,
    task_id: String,
    walk: Walk<'a>,
    visited: &'a mut HashSet<String>,
    deleted: &'a mut Vec<String>,
) -> Step<'a> {
    let Walk {
        mode, origin_path, ..
    } = walk;
    Box::pin(async move {
        if !visited.insert(task_id.clone()) {
            return Ok(());
        }
        let exists = tx
            .query_opt("SELECT 1 FROM tasks WHERE id = $1::text::uuid", &[&task_id])
            .await?;
        if exists.is_none() {
            return Ok(());
        }
        if walk
            .checked
            .is_some_and(|checked| !checked.contains(&task_id))
        {
            return Err(WriteError::Invalid(GRAPH_CHANGED.to_owned()));
        }
        if !mode.cascade {
            let child = tx
                .query_opt(
                    "SELECT 1 FROM tasks WHERE parent_task_id = $1::text::uuid LIMIT 1",
                    &[&task_id],
                )
                .await?;
            if child.is_some() {
                return Err(WriteError::HasChildren(format!(
                    "Task {task_id} has children. Use cascade=True to delete."
                )));
            }
            if !mode.unlink {
                refuse_dependents(tx, &task_id).await?;
            }
        } else {
            let children = tx
                .query(
                    "SELECT id::text FROM tasks WHERE parent_task_id = $1::text::uuid",
                    &[&task_id],
                )
                .await?;
            for child in &children {
                delete_one(tx, column(child, 0)?, walk, visited, deleted).await?;
            }
            // Never follow a dependent that is the origin or its ancestor.
            let dependents = tx
                .query(
                    "SELECT t.id::text, t.path_cache FROM tasks t
                     JOIN task_dependencies d ON d.task_id = t.id
                     WHERE d.depends_on = $1::text::uuid AND d.dep_type = 'blocks'",
                    &[&task_id],
                )
                .await?;
            for dependent in &dependents {
                let path: String = column::<Option<String>>(dependent, 1)?.unwrap_or_default();
                if !is_origin_or_ancestor(&path, origin_path) {
                    delete_one(tx, column(dependent, 0)?, walk, visited, deleted).await?;
                }
            }
        }
        // _lifecycle.py:528-537
        tx.execute(
            "DELETE FROM task_dependencies
             WHERE task_id = $1::text::uuid OR depends_on = $1::text::uuid",
            &[&task_id],
        )
        .await?;
        tx.execute(
            "UPDATE tasks SET parent_task_id = NULL WHERE parent_task_id = $1::text::uuid",
            &[&task_id],
        )
        .await?;
        if tx
            .execute("DELETE FROM tasks WHERE id = $1::text::uuid", &[&task_id])
            .await?
            == 1
        {
            deleted.push(task_id);
        }
        Ok(())
    })
}

/// `TaskHasDependentsError` (src/gobby/storage/tasks/_lifecycle.py:473-490).
async fn refuse_dependents(tx: &Transaction<'_>, task_id: &str) -> Result<(), WriteError> {
    let rows = tx
        .query(
            "SELECT t.seq_num FROM tasks t
             JOIN task_dependencies d ON d.task_id = t.id
             WHERE d.depends_on = $1::text::uuid AND d.dep_type = 'blocks'",
            &[&task_id],
        )
        .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut refs = Vec::new();
    for row in rows.iter().take(5) {
        if let Some(seq) = column::<Option<i32>>(row, 0)?.filter(|seq| *seq != 0) {
            refs.push(format!("#{seq}"));
        }
    }
    let mut shown = if refs.is_empty() {
        format!("{} task(s)", rows.len())
    } else {
        refs.join(", ")
    };
    if rows.len() > 5 {
        shown.push_str(&format!(" and {} more", rows.len() - 5));
    }
    Err(WriteError::HasDependents(format!(
        "Task {task_id} has {} dependent task(s): {shown}. \
         Use cascade=True to delete dependents, or unlink=True to preserve them.",
        rows.len()
    )))
}
