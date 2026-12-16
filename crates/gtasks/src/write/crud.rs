//! Task update and delete with their post-commit closure intent
//! (src/gobby/storage/tasks/_update_facade.py:26-137,
//! src/gobby/storage/tasks/_lifecycle.py:403-554).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::claims::{ClaimAuthorityRefusal, ClaimedTransition, require_claim_authority_locked};
use super::{WriteError, column};
use crate::close::{CloseRefusal, close_vacated_parent};
use crate::closure::ClosureEvaluator;

/// `MAX_TASK_HIERARCHY_DEPTH` (src/gobby/storage/tasks/_path_cache.py:14).
const MAX_DEPTH: i32 = 100;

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

/// Update the task, then evaluate the former parent when an open task moves out.
/// A walk failure leaves the update committed.
pub async fn update_task_with_close(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Updated, WriteWithCloseError> {
    let updated = update_task(pool, task_id, patch)
        .await
        .map_err(WriteWithCloseError::Write)?;
    if let Some(parent_id) = &updated.closure_intent {
        close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?;
    }
    Ok(updated)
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

/// A typed partial update. `None` leaves a column alone; `Some(None)` writes
/// NULL where the column allows it. Wire presence is the shared S10 rule's and is
/// decided before this type is built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub parent_task_id: Option<Option<String>>,
}

/// A committed update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updated {
    pub task_id: String,
    /// The parent an open task left by moving to a different parent. The caller
    /// hands it to the closure walk after this commit; a closed task never
    /// yields one.
    pub closure_intent: Option<String>,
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

/// Apply `patch` to `task_id` in one fenced transaction, recomputing descendant
/// paths on a parent change.
pub async fn update_task(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
) -> Result<Updated, WriteError> {
    pool.transaction(None, async |tx| {
        // _update_facade.py:63-70 and _updates.py:22-29: the origin row is held for the move.
        let origin = tx
            .query_opt(
                "SELECT parent_task_id::text, closed_at IS NOT NULL FROM tasks
                 WHERE id = $1::text::uuid FOR UPDATE",
                &[&task_id],
            )
            .await?
            .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
        let moved_from: Option<String> = column(&origin, 0)?;
        let closed: bool = column(&origin, 1)?;
        if let Some(parent) = &patch.parent_task_id {
            validate_parent(tx, task_id, parent.as_deref()).await?;
        }

        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&task_id];
        if let Some(title) = &patch.title {
            params.push(title);
            sets.push(format!("title = ${}", params.len()));
        }
        if let Some(description) = &patch.description {
            params.push(description);
            sets.push(format!("description = ${}", params.len()));
        }
        if let Some(parent) = &patch.parent_task_id {
            params.push(parent);
            sets.push(format!("parent_task_id = ${}::text::uuid", params.len()));
        }
        // _updates.py:234-235: an empty update writes nothing, updated_at included.
        if sets.is_empty() {
            return Ok(Updated {
                task_id: task_id.to_owned(),
                closure_intent: None,
            });
        }
        let row = tx
            .query_one(
                &format!(
                    "UPDATE tasks SET {}, updated_at = now() WHERE id = $1::text::uuid
                     RETURNING parent_task_id::text",
                    sets.join(", ")
                ),
                &params,
            )
            .await?;
        let mut closure_intent = None;
        if patch.parent_task_id.is_some() {
            update_descendant_paths(tx, task_id).await?;
            // _update_facade.py:104-112: only an open origin that changed parent vacates one.
            let parent: Option<String> = column(&row, 0)?;
            if !closed && moved_from != parent {
                closure_intent = moved_from;
            }
        }
        Ok(Updated {
            task_id: task_id.to_owned(),
            closure_intent,
        })
    })
    .await
}

/// `_validate_parent_task_id_update` (src/gobby/storage/tasks/_updates.py:32-72).
async fn validate_parent(
    tx: &Transaction<'_>,
    task_id: &str,
    proposed: Option<&str>,
) -> Result<(), WriteError> {
    let Some(proposed) = proposed else {
        return Ok(());
    };
    if proposed == task_id {
        return Err(WriteError::Invalid(
            "Cannot set a task as its own parent".to_owned(),
        ));
    }
    let parent = tx
        .query_opt(
            "SELECT seq_num, closed_at IS NOT NULL FROM tasks
             WHERE id = $1::text::uuid FOR UPDATE",
            &[&proposed],
        )
        .await?
        .ok_or_else(|| WriteError::Invalid(format!("Task {proposed} not found")))?;
    if column::<bool>(&parent, 1)? {
        let reference = column::<Option<i32>>(&parent, 0)?
            .filter(|seq| *seq != 0)
            .map_or_else(|| proposed.to_owned(), |seq| format!("#{seq}"));
        return Err(WriteError::Invalid(format!(
            "Parent task {reference} is closed. Reopen it, or choose an open parent, before attaching work to it."
        )));
    }
    let mut visited = HashSet::new();
    let mut ancestor = Some(proposed.to_owned());
    while let Some(id) = ancestor {
        if id == task_id {
            return Err(WriteError::Invalid(
                "Cannot set a task parent to one of its descendants".to_owned(),
            ));
        }
        if !visited.insert(id.clone()) {
            return Err(WriteError::Invalid(
                "Cannot set task parent because the parent hierarchy has a cycle".to_owned(),
            ));
        }
        let row = tx
            .query_opt(
                "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&id],
            )
            .await?
            .ok_or_else(|| WriteError::Invalid(format!("Task {id} not found")))?;
        ancestor = column(&row, 0)?;
    }
    Ok(())
}

/// `compute_path_cache` (src/gobby/storage/tasks/_path_cache.py:17-70): the dotted
/// seq chain from the root, or `None` when any link lacks a seq, is missing, cycles
/// or runs past the depth bound.
async fn path_cache(tx: &Transaction<'_>, task_id: &str) -> Result<Option<String>, WriteError> {
    let mut parts = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(task_id.to_owned());
    while let Some(id) = current {
        if parts.len() >= MAX_DEPTH as usize || !visited.insert(id.clone()) {
            return Ok(None);
        }
        let Some(row) = tx
            .query_opt(
                "SELECT seq_num, parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(seq) = column::<Option<i32>>(&row, 0)? else {
            return Ok(None);
        };
        parts.push(seq.to_string());
        current = column(&row, 1)?;
    }
    parts.reverse();
    Ok(Some(parts.join(".")))
}

/// `update_descendant_paths` (src/gobby/storage/tasks/_path_cache.py:93-161).
async fn update_descendant_paths(tx: &Transaction<'_>, task_id: &str) -> Result<(), WriteError> {
    let root = path_cache(tx, task_id).await?;
    let row = tx
        .query_one(
            "WITH RECURSIVE subtree(id, path_cache, depth, traversal_path, cycle) AS (
                 SELECT id, $1::text, 0, ARRAY[id], FALSE
                 FROM tasks WHERE id = $2::text::uuid
                 UNION ALL
                 SELECT child.id,
                        CASE
                            WHEN parent.path_cache IS NULL OR child.seq_num IS NULL THEN NULL
                            ELSE parent.path_cache || '.' || child.seq_num::text
                        END,
                        parent.depth + 1,
                        parent.traversal_path || child.id,
                        child.id = ANY(parent.traversal_path)
                 FROM tasks child
                 JOIN subtree parent ON child.parent_task_id = parent.id
                 WHERE NOT parent.cycle AND parent.depth < $3
             ),
             updated AS (
                 UPDATE tasks SET path_cache = subtree.path_cache, updated_at = now()
                 FROM subtree
                 WHERE tasks.id = subtree.id
                   AND subtree.path_cache IS NOT NULL
                   AND NOT subtree.cycle
                   AND subtree.depth < $3
                 RETURNING tasks.id
             )
             SELECT COALESCE(BOOL_OR(cycle), FALSE), COALESCE(BOOL_OR(depth >= $3), FALSE)
             FROM subtree",
            &[&root, &task_id, &MAX_DEPTH],
        )
        .await?;
    if column::<bool>(&row, 0)? {
        return Err(WriteError::Invalid(format!(
            "Cycle detected while updating descendant paths at task {task_id}"
        )));
    }
    if column::<bool>(&row, 1)? {
        return Err(WriteError::Invalid(format!(
            "Task hierarchy exceeded max depth ({MAX_DEPTH}) while updating descendants of {task_id}"
        )));
    }
    Ok(())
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

/// [`delete_task`] inside the caller's transaction. With `checked`, a task the walk reaches
/// outside that set refuses the whole delete.
async fn delete_in(
    tx: &Transaction<'_>,
    task_id: &str,
    mode: DeleteMode,
    checked: Option<&HashSet<String>>,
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
        checked,
    };
    delete_one(tx, task_id.to_owned(), walk, &mut visited).await?;
    Ok(Deleted {
        found: true,
        closure_intent,
    })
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
    let checked_set: HashSet<String> = members.iter().map(Uuid::to_string).collect();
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
                delete_one(tx, column(child, 0)?, walk, visited).await?;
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
                    delete_one(tx, column(dependent, 0)?, walk, visited).await?;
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
        tx.execute("DELETE FROM tasks WHERE id = $1::text::uuid", &[&task_id])
            .await?;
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
