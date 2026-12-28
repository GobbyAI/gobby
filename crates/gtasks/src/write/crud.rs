//! Task delete with its post-commit closure intent
//! (src/gobby/storage/tasks/_lifecycle.py:403-554). Update lives in [`super::update`] and is
//! re-exported here for existing callers.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::claims::{
    ClaimAuthorityRefusal, ClaimedTransition, release_projection, require_claim_authority_locked,
};
use super::create::{TaskRowLock, task_rows_by_depth};
use super::dependencies::TaskDependencyMutation;
use super::{WriteError, column, retry_task_graph};
use crate::close::{CloseRefusal, VacatedClose, close_vacated_parent};
use crate::closure::ClosureEvaluator;

pub use super::update::{TaskPatch, Updated, update_task, update_task_with_close};

#[cfg(test)]
#[path = "lock_order_tests.rs"]
mod lock_order_tests;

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
    Ok(delete_task_closing(pool, task_id, mode, evaluator).await?.0)
}

/// [`delete_task_with_close`], with what the walk closed for the caller's plan archive.
pub(crate) async fn delete_task_closing(
    pool: &Pool,
    task_id: &str,
    mode: DeleteMode,
    evaluator: &dyn ClosureEvaluator,
) -> Result<(Deleted, Option<VacatedClose>), WriteWithCloseError> {
    let deleted = delete_task(pool, task_id, mode)
        .await
        .map_err(WriteWithCloseError::Write)?;
    let vacated = match &deleted.closure_intent {
        Some(parent_id) => close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?,
        None => None,
    };
    Ok((deleted, vacated))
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
    retry_task_graph(
        pool,
        || async {
            pool.transaction(None, async |tx| {
                let Some(graph) = lock_delete_graph(tx, task_id, mode).await? else {
                    return Ok(Deleted {
                        found: false,
                        closure_intent: None,
                    });
                };
                let tasks = graph.task_ids();
                let holders = claim_holders(tx, &tasks.iter().cloned().collect::<Vec<_>>()).await?;
                lock_holders(tx, &holders).await?;
                delete_in(
                    tx,
                    &graph.origin.to_string(),
                    mode,
                    &Checked { tasks, holders },
                )
                .await
            })
            .await
        },
        graph_changed,
    )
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
pub(super) struct Checked {
    tasks: HashSet<String>,
    holders: Vec<Uuid>,
}

fn graph_changed(error: &WriteError) -> bool {
    matches!(error, WriteError::Invalid(message) if message == GRAPH_CHANGED)
}

/// [`delete_task`] inside the caller's transaction. A task the walk reaches
/// outside its set, or a claim holder outside its locked holders, refuses the whole delete.
pub(super) async fn delete_in(
    tx: &Transaction<'_>,
    task_id: &str,
    mode: DeleteMode,
    checked: &Checked,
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
        checked: &checked.tasks,
    };
    // Only rows this transaction removed are released; a visited id whose row was already gone
    // releases nothing.
    let mut deleted = Vec::new();
    delete_one(tx, task_id.to_owned(), walk, &mut visited, &mut deleted).await?;
    let holders = claim_holders(tx, &deleted).await?;
    if holders
        .iter()
        .any(|holder| !checked.holders.contains(holder))
    {
        return Err(WriteError::Invalid(HOLDERS_CHANGED.to_owned()));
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
    tx.query(
        "SELECT id FROM sessions WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
        &[&holders],
    )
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
/// locked FOR UPDATE, in whatever project it is, as Python's walk reads none, and must pass
/// the named task's authority rule before anything is written; one refusal rolls the whole
/// delete back. A `manage_task_claims` grant counts only in the caller's project. The
/// parent the open origin left is evaluated after commit, and a walk failure leaves the delete
/// committed.
pub(crate) async fn delete_claimed(
    pool: &Pool,
    delete: &TaskDelete,
    evaluator: &dyn ClosureEvaluator,
) -> Result<(DeleteOutcome, Option<VacatedClose>), WriteWithCloseError> {
    let deleted = retry_task_graph(
        pool,
        || async {
            pool.transaction(None, async |tx| authorized_delete_in(tx, delete).await)
                .await
        },
        |error| matches!(error, DeleteRefusal::Write(error) if graph_changed(error)),
    )
    .await;
    let (seq, deleted) = match deleted {
        Ok(deleted) => deleted,
        Err(DeleteRefusal::Stopped(outcome)) => return Ok((outcome, None)),
        Err(DeleteRefusal::Write(error)) => return Err(WriteWithCloseError::Write(error)),
    };
    let vacated = match &deleted.closure_intent {
        Some(parent_id) => close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?,
        None => None,
    };
    let outcome = DeleteOutcome {
        seq,
        kind: DeleteOutcomeKind::Deleted,
    };
    Ok((outcome, vacated))
}

async fn authorized_delete_in(
    tx: &Transaction<'_>,
    delete: &TaskDelete,
) -> Result<(Option<i32>, Deleted), DeleteRefusal> {
    // First, before any row: the authority check may hold session_variables SHARE.
    tx.acquire_lock(&ClaimedTransition).await?;
    let Some(graph) = lock_delete_graph(tx, &delete.task_id.to_string(), delete.mode).await? else {
        return Err(WriteError::NotFound(delete.task_id.to_string()).into());
    };
    let seq = graph.origin_seq;
    let stopped = |kind| DeleteRefusal::Stopped(DeleteOutcome { seq, kind });
    let tasks = graph.task_ids();
    // The grant read below may hold session_variables in SHARE mode, which a holder's variable
    // write waits on while it holds that holder's mutation lock. Every holder is therefore
    // locked first, in reopen_claimed's order, and the release takes no lock after the grant.
    let holders = claim_holders(tx, &tasks.iter().cloned().collect::<Vec<_>>()).await?;
    lock_holders(tx, &holders).await?;
    let checked_set = Checked { tasks, holders };
    // Preserve origin-first refusal, then the remaining members in ID order.
    let members = graph
        .members
        .iter()
        .filter(|member| member.id != graph.origin);
    for (task, member_seq) in
        std::iter::once((graph.origin, seq)).chain(members.map(|member| (member.id, member.seq)))
    {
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
                seq: member_seq,
                refusal,
            }));
        }
    }
    // The delete walks again; it may remove only the tasks checked above. A path_cache change
    // on an unlocked ancestor could otherwise let it reach one that was never checked.
    match delete_in(tx, &delete.task_id.to_string(), delete.mode, &checked_set).await {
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

#[derive(PartialEq)]
struct DeleteGraph {
    origin: Uuid,
    origin_seq: Option<i32>,
    members: Vec<DeleteMember>,
}

impl DeleteGraph {
    fn task_ids(&self) -> HashSet<String> {
        self.members
            .iter()
            .map(|member| member.id.to_string())
            .collect()
    }
}

#[derive(PartialEq)]
struct DeleteMember {
    id: Uuid,
    seq: Option<i32>,
    parent: Option<Uuid>,
    path: Option<String>,
}

async fn lock_delete_graph(
    tx: &Transaction<'_>,
    task: &str,
    mode: DeleteMode,
) -> Result<Option<DeleteGraph>, WriteError> {
    if mode.cascade {
        // The request can follow blocks edges. Take their key before locking any task rows.
        tx.acquire_lock(&TaskDependencyMutation).await?;
    }
    let Some(before) = read_delete_graph(tx, task, mode.cascade).await? else {
        return Ok(None);
    };
    if mode.cascade {
        let ids: Vec<_> = before
            .members
            .iter()
            .map(|member| member.id.to_string())
            .collect();
        let locked = task_rows_by_depth(tx, &ids, None, TaskRowLock::Update).await?;
        // A descendant can arrive while a parent is unlocked. Never take its row out of order.
        if locked.len() != ids.len()
            || read_delete_graph(tx, task, true).await?.as_ref() != Some(&before)
            || task_rows_by_depth(tx, &ids, None, TaskRowLock::Read).await? != locked
        {
            return Err(WriteError::Invalid(GRAPH_CHANGED.to_owned()));
        }
    }
    Ok(Some(before))
}

async fn read_delete_graph(
    tx: &Transaction<'_>,
    task: &str,
    cascade: bool,
) -> Result<Option<DeleteGraph>, WriteError> {
    let query = if cascade {
        "SELECT id, seq_num, parent_task_id, path_cache FROM tasks WHERE id = $1::text::uuid"
    } else {
        "SELECT id, seq_num, parent_task_id, path_cache FROM tasks WHERE id = $1::text::uuid FOR UPDATE"
    };
    let Some(row) = tx.query_opt(query, &[&task]).await? else {
        return Ok(None);
    };
    let origin = delete_member(&row)?;
    let (origin_id, origin_seq) = (origin.id, origin.seq);
    let members = if cascade {
        let walked =
            cascade_members(tx, origin_id, origin.path.as_deref().unwrap_or_default()).await?;
        let ids: Vec<_> = walked.iter().copied().collect();
        let rows = tx.query(
            "SELECT id, seq_num, parent_task_id, path_cache FROM tasks WHERE id = ANY($1) ORDER BY id",
            &[&ids],
        ).await?;
        if rows.len() != ids.len() {
            return Err(WriteError::Invalid(GRAPH_CHANGED.to_owned()));
        }
        rows.iter().map(delete_member).collect::<Result<_, _>>()?
    } else {
        vec![origin]
    };
    Ok(Some(DeleteGraph {
        origin: origin_id,
        origin_seq,
        members,
    }))
}

fn delete_member(row: &tokio_postgres::Row) -> Result<DeleteMember, WriteError> {
    Ok(DeleteMember {
        id: column(row, 0)?,
        seq: column(row, 1)?,
        parent: column(row, 2)?,
        path: column(row, 3)?,
    })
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
    checked: &'a HashSet<String>,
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
        if !walk.checked.contains(&task_id) {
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
