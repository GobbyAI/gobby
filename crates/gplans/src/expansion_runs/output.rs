//! The run-store writes of an apply or a reset, each inside the caller's transaction
//! (`storage/expansion_runs.py:333-433`).

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ExpansionRun, timestamp};

/// The newest runs of a task, newest first.
pub async fn list_for_task(
    tx: &Transaction<'_>,
    parent_task_id: Uuid,
    limit: i64,
) -> Result<Vec<ExpansionRun>, TransactionError> {
    tx.query_as(
        "SELECT * FROM expansion_runs WHERE parent_task_id = $1 ORDER BY created_at DESC LIMIT $2",
        &[&parent_task_id, &limit],
    )
    .await
}

/// Moves a compiled run to `applying` and holds its row. `None` when the run is in another state.
pub async fn mark_applying(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as(
        "UPDATE expansion_runs SET status = 'applying', updated_at = NOW()
         WHERE id = $1 AND status = 'compiled' RETURNING *",
        &[&id],
    )
    .await
}

/// Completes an applying run with the tasks it produced.
pub async fn save_apply_result(
    tx: &Transaction<'_>,
    id: Uuid,
    task_id_map: &Value,
    created_task_ids: &Value,
    checkpoints: &Value,
) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as(
        "UPDATE expansion_runs
         SET status = 'completed', task_id_map_json = $2, created_task_ids_json = $3,
             checkpoints_json = $4, completed_at = NOW(), updated_at = NOW()
         WHERE id = $1 AND status = 'applying' RETURNING *",
        &[&id, &task_id_map, &created_task_ids, &checkpoints],
    )
    .await
}

/// Appends one structured log entry.
pub async fn append_log(
    tx: &Transaction<'_>,
    id: Uuid,
    level: &str,
    message: &str,
    extra: Value,
) -> Result<(), TransactionError> {
    let entry = json!([{
        "timestamp": timestamp(chrono::Utc::now()),
        "level": level,
        "message": message,
        "extra": extra,
    }]);
    tx.execute(
        "UPDATE expansion_runs
         SET logs_json = COALESCE(logs_json, '[]'::jsonb) || $2, updated_at = NOW()
         WHERE id = $1",
        &[&id, &entry],
    )
    .await?;
    Ok(())
}
