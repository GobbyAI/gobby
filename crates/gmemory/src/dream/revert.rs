use std::time::SystemTime;

use gobby_core::{
    embedding_generation::EmbeddingGenerationState,
    postgres_pool::{Transaction, TransactionError},
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{
    DreamApplyError, DreamStore,
    journal::{self, Snapshot},
    store::RESTART_RESUME_PENDING,
};
use crate::write::store::{append, lock_memories};

// The native owner runs one reversal at a time. Snapshot transactions can commit
// separately so one failed restore does not undo the other restored rows.
static REVERT_LOCK: Mutex<()> = Mutex::const_new(());

enum Outcome {
    Restored,
    Deleted,
    Missing,
    Conflict,
    Invalid(&'static str),
    Terminal(Value),
}

impl DreamStore {
    /// Revert applied snapshots newest first and persist the run's terminal outcome.
    pub async fn revert_run(
        &self,
        run_id: Uuid,
        now: SystemTime,
    ) -> Result<Value, DreamApplyError> {
        let _revert = REVERT_LOCK.lock().await;
        let (response, snapshots) = self
            .pool
            .transaction(None, async |tx| {
                if let Some(response) = lock_run_response(tx, run_id).await? {
                    return Ok::<_, DreamApplyError>((Some(response), Vec::new()));
                }
                Ok((None, journal::applied_snapshots(tx, run_id).await?))
            })
            .await?;
        if let Some(response) = response {
            return Ok(response);
        }

        let projections = EmbeddingGenerationState::new(self.pool.clone());
        let mut restored = 0;
        let mut deleted = 0;
        let mut conflicts = Vec::new();
        let mut failures = Vec::new();
        for snapshot in &snapshots {
            let result = self
                .pool
                .transaction(None, async |tx| {
                    if let Some(response) = lock_run_response(tx, run_id).await? {
                        return Ok(Outcome::Terminal(response));
                    }
                    revert_snapshot(tx, &projections, snapshot, now).await
                })
                .await;
            match result {
                Ok(Outcome::Restored) => restored += 1,
                Ok(Outcome::Deleted) => deleted += 1,
                Ok(Outcome::Missing) => {}
                Ok(Outcome::Conflict) => conflicts.push(json!({
                    "snapshot_id": snapshot.id,
                    "memory_id": snapshot.memory_id,
                    "reason": "newer mutation owns action-restored columns",
                })),
                Ok(Outcome::Invalid(reason)) => failures.push(json!({
                    "snapshot_id": snapshot.id,
                    "error": format!("Snapshot {} {reason}", snapshot.id),
                })),
                Ok(Outcome::Terminal(response)) => return Ok(response),
                Err(
                    error @ DreamApplyError::Transaction(
                        TransactionError::IndeterminateCommit(_)
                        | TransactionError::Stale(_)
                        | TransactionError::Unfenced,
                    ),
                ) => return Err(error),
                Err(error) => failures.push(json!({
                    "snapshot_id": snapshot.id, "error": error.to_string(),
                })),
            }
        }

        self.pool
            .transaction(None, async |tx| {
                if let Some(response) = lock_run_response(tx, run_id).await? {
                    return Ok(response);
                }
                if failures.is_empty() {
                    tx.execute(
                        "UPDATE memory_dream_runs SET status = 'reverted', reverted_at = $2,
                             completed_at = $2, updated_at = $2 WHERE id = $1",
                        &[&run_id, &now],
                    )
                    .await?;
                    return Ok(json!({
                        "success": true, "run_id": run_id, "restored": restored,
                        "deleted_created_memories": deleted, "conflicts": conflicts,
                    }));
                }
                let error = format!(
                    "Failed to revert {} memory dream snapshot(s)",
                    failures.len()
                );
                let mut summary = json!({
                    "restored": restored, "deleted_created_memories": deleted,
                    "conflicts": conflicts, "secondary_sync_failures": [],
                    "errors": failures.len(), "error_details": failures,
                });
                tx.execute(
                    "UPDATE memory_dream_runs SET status = 'revert_failed', completed_at = $2,
                         updated_at = $2, summary = $3::text::jsonb, error = $4 WHERE id = $1",
                    &[&run_id, &now, &summary.to_string(), &error],
                )
                .await?;
                summary["success"] = json!(false);
                summary["run_id"] = json!(run_id);
                summary["status"] = json!("revert_failed");
                summary["error"] = json!(error);
                Ok(summary)
            })
            .await
    }
}

async fn lock_run_response(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<Value>, DreamApplyError> {
    let row = tx
        .query_opt(
            "SELECT status, COALESCE(options ->> $2::text = 'true', FALSE)
             FROM memory_dream_runs WHERE id = $1 FOR UPDATE",
            &[&run_id, &RESTART_RESUME_PENDING],
        )
        .await?;
    let response = match row
        .as_ref()
        .map(|row| (row.get::<_, &str>(0), row.get::<_, bool>(1)))
    {
        None => Some(json!({"success": false, "error": format!("Dream run not found: {run_id}")})),
        Some(("reverted", _)) => {
            Some(json!({"success": true, "run_id": run_id, "already_reverted": true}))
        }
        Some(("revert_forfeited", _)) => Some(json!({
            "success": false, "run_id": run_id, "status": "revert_forfeited",
            "error": "Dream run cannot be reverted because its snapshots were forfeited",
        })),
        Some((status @ ("started" | "running"), _)) | Some((status @ "interrupted", true)) => {
            Some(json!({
                "success": false, "run_id": run_id, "status": status,
                "error": "Dream run cannot be reverted while it can still apply actions",
            }))
        }
        Some(_) => None,
    };
    Ok(response)
}

async fn revert_snapshot(
    tx: &Transaction<'_>,
    projections: &EmbeddingGenerationState,
    snapshot: &Snapshot,
    now: SystemTime,
) -> Result<Outcome, DreamApplyError> {
    let Snapshot {
        memory_id,
        action,
        before,
        after,
        ..
    } = snapshot;
    if !(before.is_object() || before.is_null()) || !after.is_object() {
        return Ok(Outcome::Invalid("lacks restorable row data"));
    }
    let id = json!(memory_id);
    if after["id"] != id || (before.is_object() && before["id"] != id) {
        return Ok(Outcome::Invalid("does not identify the snapshot memory"));
    }
    let (owned, assignments): (&[_], &str) = match action.as_str() {
        "keep" => (&[], ""),
        "refresh" => (
            &["content", "tags"],
            "content = data->>'content', tags = data->'tags',
             graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending',",
        ),
        "promote" => (&["is_global"], "is_global = (data->>'is_global')::boolean,"),
        "review" | "delete" => (
            &["deleted_at", "dream_action"],
            // A reconcile may have deleted the hidden memory's graph node.
            "deleted_at = (data->>'deleted_at')::timestamptz, dream_action = data->>'dream_action',
             graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending',",
        ),
        _ => return Ok(Outcome::Invalid("has an unsupported action")),
    };
    lock_memories(tx, std::iter::once(*memory_id)).await?;
    let Some(current) = journal::lock_memory(tx, *memory_id).await? else {
        return Ok(Outcome::Missing);
    };
    let fence = ["deleted_at", "project_id", "is_global"];
    if fence
        .iter()
        .chain(owned.iter())
        .any(|&key| current[key] != after[key])
    {
        return Ok(Outcome::Conflict);
    }
    if before.is_null() {
        // Legacy creation snapshots may be deleted only if the captured row still
        // owns the memory, since a physical delete removes every field.
        let creation_fence = [
            "content",
            "tags",
            "memory_type",
            "rationale",
            "updated_at",
            "dream_due_version",
        ];
        if creation_fence.iter().any(|&key| current[key] != after[key]) {
            return Ok(Outcome::Conflict);
        }
        tx.execute("DELETE FROM memories WHERE id = $1", &[memory_id])
            .await?;
        append(tx, projections, *memory_id, true).await?;
        return Ok(Outcome::Deleted);
    }
    let crossrefs = match before.get("_crossrefs") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(edges))
            if edges
                .iter()
                .all(|edge| edge["source_id"] == id || edge["target_id"] == id) =>
        {
            edges
        }
        Some(_) => return Ok(Outcome::Invalid("contains invalid cross-references")),
    };
    let sql = format!(
        "WITH captured AS (SELECT $2::text::jsonb AS data)
         UPDATE memories SET {assignments} updated_at = $3, last_dreamed_at = NULL,
             dream_due_version = dream_due_version + 1, vector_needs_reindex = TRUE
         FROM captured WHERE id = $1"
    );
    tx.execute(&sql, &[memory_id, &before.to_string(), &now])
        .await?;
    journal::restore_crossrefs(tx, *memory_id, crossrefs).await?;
    let tombstone = match action.as_str() {
        "delete" | "review" => !before["deleted_at"].is_null(),
        _ => !current["deleted_at"].is_null(),
    };
    append(tx, projections, *memory_id, tombstone).await?;
    Ok(Outcome::Restored)
}
