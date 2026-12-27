//! Shared lookup of the session bound to a live agent run.

use uuid::Uuid;

use crate::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use crate::session_variables::SessionVariableTransfer;

const LIVE_RUN: &str = "run.status IN ('pending', 'running')";
const LIVE_CHILD_SCOPE: &str = "child.agent_run_id = run.id AND child.project_id = $2
    AND ($3::uuid IS NULL OR (run.machine_id = $3 AND child.machine_id = $3))";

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
    let query = format!(
        "SELECT run.child_session_id FROM agent_runs run
         JOIN sessions child ON child.id = run.child_session_id
         WHERE run.id = $1 AND {LIVE_RUN} AND {LIVE_CHILD_SCOPE}"
    );
    let row = pool
        .transaction(None, async |tx| {
            tx.query_opt(&query, &[&run_id, &project_id, &machine])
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

/// Verify the session a run-bound capability may write variables for in this transaction.
/// A mutual child takes precedence. Without one, only the credential session's own backlink
/// authorizes a write. A foreign binding or an ended run cannot authorize either session.
/// The caller must use the returned ID before committing the same fenced transaction.
pub async fn verified_run_session_for_variable_write(
    tx: &Transaction<'_>,
    run_id: Uuid,
    session_id: Uuid,
    project_id: Uuid,
    machine_id: Uuid,
) -> Result<Option<Uuid>, TransactionError> {
    // Read the pointer to determine which variable locks to take. Its value is verified
    // again under row locks. Clear takes these advisory locks before locking session rows.
    let Some(run) = tx
        .query_opt(
            "SELECT child_session_id FROM agent_runs WHERE id = $1",
            &[&run_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let child_id: Option<Uuid> = run.try_get(0).map_err(RowError::from)?;
    tx.acquire_lock(&SessionVariableTransfer::new(
        std::iter::once(session_id).chain(child_id),
    ))
    .await?;

    // Lock the verified run before locking either session. A moved pointer cannot authorize
    // a write with the old set of advisory locks.
    let lock_run = format!(
        "SELECT run.id FROM agent_runs run
         WHERE run.id = $1 AND {LIVE_RUN} AND run.machine_id = $2
           AND run.child_session_id IS NOT DISTINCT FROM $3
         FOR SHARE"
    );
    if tx
        .query_opt(&lock_run, &[&run_id, &machine_id, &child_id])
        .await?
        .is_none()
    {
        return Ok(None);
    }

    // Lock the sessions in the same order as their variable locks and hold the binding
    // stable through the write. The caller's transaction bounds concurrent row lock waits.
    let query = format!(
        "WITH locked_sessions AS MATERIALIZED (
             SELECT id, agent_run_id, project_id, machine_id FROM sessions
             WHERE id = $4 OR id = $5
             ORDER BY id FOR SHARE
         )
         SELECT CASE WHEN {LIVE_CHILD_SCOPE} THEN child.id END AS live_child,
                COALESCE(signed.agent_run_id = run.id, FALSE) AS own_backlink
         FROM agent_runs run
         JOIN locked_sessions signed ON signed.id = $4
         LEFT JOIN locked_sessions child ON child.id = run.child_session_id
         WHERE run.id = $1 AND signed.project_id = $2 AND signed.machine_id = $3
           AND (signed.agent_run_id IS NULL OR signed.agent_run_id = run.id)
           AND (run.child_session_id IS NULL
                OR (child.project_id = $2 AND child.machine_id = $3
                    AND (child.agent_run_id IS NULL OR child.agent_run_id = run.id)))"
    );
    let Some(binding) = tx
        .query_opt(
            &query,
            &[&run_id, &project_id, &machine_id, &session_id, &child_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let live_child: Option<Uuid> = binding.try_get("live_child").map_err(RowError::from)?;
    let own_backlink: bool = binding.try_get("own_backlink").map_err(RowError::from)?;
    Ok(live_child.or(own_backlink.then_some(session_id)))
}
