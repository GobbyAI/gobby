//! Task update and delete with their post-commit closure intent
//! (src/gobby/storage/tasks/_update_facade.py:26-137,
//! src/gobby/storage/tasks/_lifecycle.py:403-554).

use gobby_core::postgres_pool::Pool;

use super::WriteError;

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
    _pool: &Pool,
    _task_id: &str,
    _patch: &TaskPatch,
) -> Result<Updated, WriteError> {
    Err(WriteError::NotImplemented("update_task"))
}

/// Delete `task_id` in one fenced transaction.
pub async fn delete_task(
    _pool: &Pool,
    _task_id: &str,
    _mode: DeleteMode,
) -> Result<Deleted, WriteError> {
    Err(WriteError::NotImplemented("delete_task"))
}
