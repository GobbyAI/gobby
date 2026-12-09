//! Transaction-scoped access to agent-owned rows for the sessions family.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use std::time::SystemTime;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLink {
    Parent,
    Child,
    Claimed,
    Any,
}

#[derive(Debug, Clone, Copy)]
pub enum RunSelector<'a> {
    RunIds(&'a [Uuid]),
    SessionIds { ids: &'a [Uuid], link: SessionLink },
    Active,
}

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

pub async fn run_rows(
    _tx: &Transaction<'_>,
    _selector: RunSelector<'_>,
) -> Result<Vec<RunRow>, TransactionError> {
    Ok(Vec::new())
}

pub async fn move_run_lineage(
    _tx: &Transaction<'_>,
    _session_ids: &[Uuid],
    _successor_id: Uuid,
) -> Result<Vec<Uuid>, TransactionError> {
    Ok(Vec::new())
}

pub async fn containing_worktree_id(
    _tx: &Transaction<'_>,
    _machine_id: Uuid,
    _project_id: Uuid,
    _workspace_path: &str,
) -> Result<Option<Uuid>, TransactionError> {
    Ok(None)
}
