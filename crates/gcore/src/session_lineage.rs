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
    Ok(live_run_child(pool, run_id, project_id, None)
        .await?
        .unwrap_or(session_id))
}

/// Return the child session a live run is mutually bound to in this project, if any.
///
/// The run must be pending or running and its child must name it back from `project_id`.
/// With `machine`, both the run and the child must be recorded on that machine. A database
/// error is returned, never read as "no child".
pub async fn live_run_child(
    pool: &Pool,
    run_id: Uuid,
    project_id: Uuid,
    machine: Option<Uuid>,
) -> Result<Option<Uuid>, TransactionError> {
    let row = pool
        .transaction(None, async |tx| {
            tx.query_opt(
                "SELECT run.child_session_id FROM agent_runs run
                 JOIN sessions child ON child.id = run.child_session_id
                 WHERE run.id = $1 AND run.status IN ('pending', 'running')
                   AND child.agent_run_id = run.id AND child.project_id = $2
                   AND ($3::uuid IS NULL
                        OR (run.machine_id = $3 AND child.machine_id = $3))",
                &[&run_id, &project_id, &machine],
            )
            .await
        })
        .await?;
    match row {
        Some(row) => Ok(Some(
            row.try_get("child_session_id").map_err(RowError::from)?,
        )),
        None => Ok(None),
    }
}
