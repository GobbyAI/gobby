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
    let Some(row) = tx
        .query_opt(MOVE_CHILD_SESSION, &[&run_id, &child_session_id])
        .await?
    else {
        return Ok(ChildSessionMove::Missing);
    };
    let terminal: Option<Uuid> = row.try_get(0)?;
    let prior: Option<Uuid> = row.try_get(1)?;
    let cleared_pane = match (terminal, prior) {
        (Some(terminal), Some(prior)) if prior != child_session_id => {
            gobby_terminals::clear_pane_label(tx, terminal).await?
        }
        _ => None,
    };
    if let (Some(workspaces), Some(pane)) = (workspaces, cleared_pane) {
        // Detached, as the SessionStart rebind's announcement is, so the caller never waits
        // on the workspace fence.
        let workspaces = Arc::clone(workspaces);
        tx.after_commit(Box::new(move || {
            tokio::spawn(async move { workspaces.publish_pane_label(pane).await });
            Ok(())
        }));
    }
    Ok(ChildSessionMove::Moved { cleared_pane })
}

/// Lock the run, point it at the new child session, and return the run's own pending or live
/// terminal with the child session the run named before the move.
const MOVE_CHILD_SESSION: &str = "
    WITH prior AS (
        SELECT id, child_session_id FROM agent_runs WHERE id = $1 FOR UPDATE
    )
    UPDATE agent_runs AS run
    SET child_session_id = $2, updated_at = now()
    FROM prior WHERE run.id = prior.id
    RETURNING (SELECT t.id FROM terminals t
               WHERE t.id = run.terminal_id AND t.agent_run_id = run.id
                 AND t.state IN ('pending', 'live')) AS terminal_id,
              prior.child_session_id AS prior_session_id";
