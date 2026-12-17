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
    let mut memory = decode_memory(memory)?;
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

fn decode_memory(memory: &str) -> Result<Value, DreamApplyError> {
    let mut memory: Value = serde_json::from_str(memory)?;
    if memory["tags"].is_null() {
        memory["tags"] = json!([]);
    }
    normalize_timestamps(&mut memory)?;
    Ok(memory)
}

pub(super) async fn lock_memory(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<Value>, DreamApplyError> {
    let row = tx
        .query_opt(
            "SELECT to_jsonb(m)::text FROM memories AS m WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?;
    row.as_ref()
        .map(|row| decode_memory(row.get(0)))
        .transpose()
}

pub(super) struct Snapshot {
    pub id: i32,
    pub memory_id: Uuid,
    pub action: String,
    pub before: Value,
    pub after: Value,
}

pub(super) async fn applied_snapshots(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Vec<Snapshot>, DreamApplyError> {
    let rows = tx
        .query(
            "SELECT id, memory_id, action, COALESCE(before_data::text, 'null'),
                    COALESCE(after_data::text, 'null')
             FROM memory_dream_snapshots WHERE run_id = $1 AND applied ORDER BY id DESC",
            &[&run_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Snapshot {
                id: row.get(0),
                memory_id: row.get(1),
                action: row.get(2),
                before: serde_json::from_str(row.get(3))?,
                after: serde_json::from_str(row.get(4))?,
            })
        })
        .collect()
}

pub(super) async fn restore_crossrefs(
    tx: &Transaction<'_>,
    id: Uuid,
    crossrefs: &[Value],
) -> Result<(), DreamApplyError> {
    tx.execute(
        "DELETE FROM memory_crossrefs WHERE source_id = $1 OR target_id = $1",
        &[&id],
    )
    .await?;
    if !crossrefs.is_empty() {
        tx.execute(
            "INSERT INTO memory_crossrefs(source_id,target_id,similarity,created_at)
             SELECT source_id,target_id,similarity,created_at
             FROM jsonb_to_recordset($1::text::jsonb)
                  AS edge(source_id uuid,target_id uuid,similarity real,created_at timestamptz)
             ON CONFLICT (source_id,target_id) DO UPDATE
             SET similarity = EXCLUDED.similarity, created_at = EXCLUDED.created_at",
            &[&json!(crossrefs).to_string()],
        )
        .await?;
    }
    Ok(())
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
