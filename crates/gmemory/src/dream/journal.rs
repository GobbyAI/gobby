use gobby_core::postgres_pool::Transaction;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamApplyError, PlannedAction};
use crate::model::normalize_timestamps;

pub(super) async fn selected_memory(
    tx: &Transaction<'_>,
    candidate: &PlannedAction,
) -> Result<Option<Value>, DreamApplyError> {
    let row = tx
        .query_opt(
            "SELECT to_jsonb(m)::text FROM memories AS m
             WHERE id = $1 AND dream_due_version = $2 AND updated_at = $3
               AND project_id = $4 AND is_global = $5 AND deleted_at IS NULL
             FOR UPDATE",
            &[
                &candidate.memory_id,
                &candidate.due_version,
                &candidate.updated_at,
                &candidate.project_id,
                &candidate.is_global,
            ],
        )
        .await?;
    match row {
        Some(row) => Ok(Some(
            snapshot_data(tx, candidate.memory_id, row.get(0)).await?,
        )),
        None => Ok(None),
    }
}

pub(super) async fn read_memory(tx: &Transaction<'_>, id: Uuid) -> Result<Value, DreamApplyError> {
    let row = tx
        .query_one(
            "SELECT to_jsonb(m)::text FROM memories AS m WHERE id = $1",
            &[&id],
        )
        .await?;
    snapshot_data(tx, id, row.get(0)).await
}

async fn snapshot_data(
    tx: &Transaction<'_>,
    id: Uuid,
    memory: &str,
) -> Result<Value, DreamApplyError> {
    let mut memory: Value = serde_json::from_str(memory)?;
    if memory["tags"].is_null() {
        memory["tags"] = json!([]);
    }
    normalize_timestamps(&mut memory)?;
    let crossrefs = tx
        .query(
            "SELECT to_jsonb(c)::text FROM memory_crossrefs AS c
             WHERE source_id = $1 OR target_id = $1 ORDER BY source_id, target_id",
            &[&id],
        )
        .await?;
    let mut captured = Vec::with_capacity(crossrefs.len());
    for row in crossrefs {
        let mut crossref = serde_json::from_str(row.get(0))?;
        normalize_timestamps(&mut crossref)?;
        captured.push(crossref);
    }
    memory["_crossrefs"] = Value::Array(captured);
    Ok(memory)
}

pub(super) async fn insert(
    tx: &Transaction<'_>,
    run_id: Uuid,
    memory_id: Uuid,
    action: &str,
    before: &Value,
) -> Result<i32, DreamApplyError> {
    let row = tx
        .query_one(
            "INSERT INTO memory_dream_snapshots (run_id, memory_id, action, before_data)
             VALUES ($1, $2, $3, $4::text::jsonb) RETURNING id",
            &[&run_id, &memory_id, &action, &before.to_string()],
        )
        .await?;
    Ok(row.get(0))
}

pub(super) async fn complete(
    tx: &Transaction<'_>,
    id: i32,
    after: &Value,
) -> Result<(), DreamApplyError> {
    tx.execute(
        "UPDATE memory_dream_snapshots SET after_data = $2::text::jsonb, applied = TRUE WHERE id = $1",
        &[&id, &after.to_string()],
    )
    .await?;
    Ok(())
}
