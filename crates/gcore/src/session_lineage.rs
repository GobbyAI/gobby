//! Shared lookup of the session bound to a live agent run.

use uuid::Uuid;

use crate::postgres_pool::{Pool, RowError, TransactionError};

/// Return the session a run-bound capability now speaks for.
///
/// Only a live mutual binding between the run and its child in this project counts; clear
/// lineage never confers authority. Without a run, or without such a binding, the answer is
/// `session_id`. A database error is returned, never read as "no run".
pub async fn current_run_session_id(
    pool: &Pool,
    run_id: Option<Uuid>,
    session_id: Uuid,
    project_id: Uuid,
) -> Result<Uuid, TransactionError> {
    let Some(run_id) = run_id else {
        return Ok(session_id);
    };
    let row = pool
        .transaction(None, async |tx| {
            tx.query_opt(
                "SELECT run.child_session_id FROM agent_runs run
                 JOIN sessions child ON child.id = run.child_session_id
                 WHERE run.id = $1 AND run.status IN ('pending', 'running')
                   AND child.agent_run_id = run.id AND child.project_id = $2",
                &[&run_id, &project_id],
            )
            .await
        })
        .await?;
    match row {
        Some(row) => Ok(row.try_get("child_session_id").map_err(RowError::from)?),
        None => Ok(session_id),
    }
}
