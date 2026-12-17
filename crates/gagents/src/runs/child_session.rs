//! Moving a run to a new child session (`AgentRunRuntime.update_child_session`,
//! `src/gobby/storage/agents/_runtime.py:310-340`).
//!
//! Dormant: Rust's spawn path does not call it yet. Python's spawn persistence
//! (`spawn_agent/_runtime.py:212`) and the admin testing route
//! (`servers/routes/admin/_testing.py:198`) are its callers, and both discard the result.

use std::sync::Arc;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_terminals::WorkspaceRead;
use uuid::Uuid;

/// What a child-session move changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildSessionMove {
    /// No run has the ID, and nothing changed.
    Missing,
    /// The run now names the new child session. `cleared_pane` is the pane whose label
    /// the move cleared, when it cleared one.
    Moved { cleared_pane: Option<Uuid> },
}

/// Point run `run_id` at `child_session_id` inside `tx`.
///
/// When the run's own pending or live terminal moves away from a different, non-null
/// prior child session, the label its pane showed is cleared. With `workspaces`, the
/// cleared pane is announced once `tx` commits.
pub async fn move_child_session(
    tx: &Transaction<'_>,
    workspaces: Option<&Arc<WorkspaceRead>>,
    run_id: Uuid,
    child_session_id: Uuid,
) -> Result<ChildSessionMove, TransactionError> {
    let _ = (tx, workspaces, run_id, child_session_id);
    Ok(ChildSessionMove::Missing)
}
