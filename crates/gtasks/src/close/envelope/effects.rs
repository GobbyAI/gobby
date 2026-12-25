//! Best-effort effects of a committed explicit task close.

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod plan;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use serde_json::{Map, Value, json};
use uuid::Uuid;

async fn lock_committed_close(
    tx: &Transaction<'_>,
    task: &str,
    stamp: &str,
) -> Result<bool, TransactionError> {
    // Reopen and reclaim update this row. Keep the checked closure stable through the effect.
    Ok(tx.query_opt(
        "SELECT id FROM tasks WHERE id = $1::text::uuid AND closed_at = $2::text::timestamptz FOR SHARE",
        &[&task, &stamp],
    ).await?.is_some())
}

/// Archive the plan of each epic among `tasks`, all closed by one close at `stamp`. Every
/// failure is logged and changes nothing for the caller or the next task.
///
/// The work runs in its own task: a caller that goes away can neither stop it between two
/// plans nor, while a plan's row commits, make the file move back. It carries the request's
/// write fence, so it never writes under a later lease.
///
/// The archive's no-follow moves exist only on Linux and Apple platforms. Elsewhere no plan is
/// archived, and one warning per close gives the count of closed tasks left unchecked.
pub(crate) async fn archive_closed_plans(
    pool: Arc<Pool>,
    tasks: Vec<String>,
    stamp: String,
    machine: String,
) {
    let archive = tokio::spawn(FenceCapture::carry(async move {
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        for task in &tasks {
            plan::archive_terminal_plan(&pool, task, &stamp, &machine).await;
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        {
            if !tasks.is_empty() {
                tracing::warn!(
                    target: "gobby.tasks",
                    "plan archiving is unavailable on this platform: {} closed tasks were not \
                     checked for a plan",
                    tasks.len()
                );
            }
            drop((pool, stamp, machine));
        }
    }));
    if archive.await.is_err() {
        tracing::warn!(target: "gobby.tasks", "the plan archive stopped early");
    }
}

pub(super) async fn link_closing_session(pool: &Pool, task: &str, stamp: &str, session: Uuid) {
    let result: Result<(), TransactionError> = pool
        .fenced_transaction(None, async |tx| {
            if !lock_committed_close(tx, task, stamp).await? {
                return Ok(());
            }
            tx.execute(
                "INSERT INTO session_tasks (session_id, task_id, action)
                 SELECT $2, id, 'closed' FROM tasks
                 WHERE id = $1::text::uuid AND closed_at IS NOT NULL AND closed_in_session_id = $2
                 ON CONFLICT (session_id, task_id, action) DO NOTHING",
                &[&task, &session],
            )
            .await?;
            Ok(())
        })
        .await;
    if result.is_err() {
        tracing::debug!(target: "gobby.tasks", %task, "could not link closing session");
    }
}

const CLAIM_MAPS: &[&str] = &[
    "claimed_tasks",
    "task_edited_files",
    "task_edited_file_checkouts",
    "task_edited_file_times",
    "task_live_edit_starts",
];
const CLAIM_KEYS: &[&str] = &[
    "active_task_id",
    "task_claimed",
    "task_has_commits",
    "claimed_tasks",
    "task_edited_files",
    "task_edited_file_checkouts",
    "task_edited_file_times",
    "task_live_edit_starts",
];

pub(super) async fn clear_finished_claim(
    pool: &Pool,
    task: &str,
    stamp: &str,
    owner: Uuid,
    has_commits: bool,
) {
    let result: Result<(), SessionVariableError> = pool
        .fenced_transaction(None, async |tx| {
            if !lock_committed_close(tx, task, stamp).await? {
                return Ok(());
            }
            if has_commits {
                // Claim transfer takes this advisory key before locking the session row.
                tx.acquire_lock(&SessionVariableMutation { session_id: owner })
                    .await?;
                tx.query_opt(
                    "SELECT id FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
                    &[&owner],
                )
                .await?;
            }
            let edits_remain = mutate_in(tx, owner, CLAIM_KEYS, false, |variables| {
                let edits_remain = remove_finished_claim(variables, task);
                (edits_remain, true)
            })
            .await?;
            if has_commits && !edits_remain {
                tx.execute(
                    "UPDATE sessions SET had_edits = FALSE, updated_at = now() WHERE id = $1",
                    &[&owner],
                )
                .await?;
            }
            Ok(())
        })
        .await;
    if result.is_err() {
        tracing::warn!(target: "gobby.tasks", %task, "could not clean finished claim");
    }
}

fn remove_finished_claim(variables: &mut Map<String, Value>, task: &str) -> bool {
    for &key in CLAIM_MAPS {
        if let Some(ledger) = variables.get_mut(key) {
            if let Some(entries) = ledger.as_object_mut() {
                entries.shift_remove(task);
            } else {
                *ledger = Value::Object(Map::new());
            }
        }
    }
    for key in ["claimed_tasks", "task_edited_files"] {
        variables
            .entry(key.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    let claims = variables["claimed_tasks"].as_object();
    let has_claims = claims.is_some_and(|claims| !claims.is_empty());
    let active = variables.get("active_task_id").and_then(Value::as_str);
    if !active.is_some_and(|active| claims.is_some_and(|claims| claims.contains_key(active))) {
        variables.insert("active_task_id".to_owned(), Value::Null);
    }
    variables.insert("task_claimed".to_owned(), Value::Bool(has_claims));
    if !has_claims {
        variables.insert("task_has_commits".to_owned(), Value::Bool(false));
    }
    variables["task_edited_files"]
        .as_object()
        .is_some_and(|edits| !edits.is_empty())
}

const PENDING_REVIEWS: &str = "_memory_pending_task_reviews";
const REVIEW_RECORDS: &str = "_memory_task_review_records";
const REVIEW_DELIVERED: &str = "_memory_review_stop_delivered";
const MEMORY_KEYS: &[&str] = &[PENDING_REVIEWS, REVIEW_RECORDS, REVIEW_DELIVERED];

pub(super) async fn queue_memory_review(
    pool: &Pool,
    task: &str,
    stamp: &str,
    owner: Uuid,
    changes_summary: &str,
    has_commits: bool,
) {
    let summary = py_strip(changes_summary);
    if summary.is_empty() {
        return;
    }
    let result: Result<Option<(Uuid, String)>, SessionVariableError> = pool
        .fenced_transaction(None, async |tx| {
            let Some(row) = tx.query_opt(
                "SELECT closed_at, seq_num, category, commits FROM tasks t
                 WHERE id = $1::text::uuid AND closed_at = $2::text::timestamptz AND closed_reason = 'done'
                 AND lower(task_type) <> 'epic'
                 AND NOT EXISTS (SELECT 1 FROM tasks WHERE parent_task_id = t.id)
                 FOR SHARE OF t",
                &[&task, &stamp],
            ).await? else {
                return Ok(None);
            };
            let category: Option<String> = row.try_get(2).map_err(TransactionError::from)?;
            let commits: Option<Value> = row.try_get(3).map_err(TransactionError::from)?;
            if matches!(category.unwrap_or_default().to_ascii_lowercase().as_str(), "code" | "config" | "docs" | "refactor" | "test")
                && !has_commits
                && !commits.as_ref().and_then(Value::as_array).is_some_and(|commits| !commits.is_empty())
            {
                return Ok(None);
            }
            let Some(target) = tx.query_opt(
                "WITH RECURSIVE lineage AS (
                    SELECT id, parent_session_id, agent_run_id, agent_depth, ARRAY[id] AS seen
                    FROM sessions WHERE id = $1
                    UNION ALL
                    SELECT s.id, s.parent_session_id, s.agent_run_id, s.agent_depth, l.seen || s.id
                    FROM sessions s JOIN lineage l ON s.id = l.parent_session_id
                    WHERE NOT s.id = ANY(l.seen) AND cardinality(l.seen) < 1000
                 ) SELECT id FROM lineage WHERE agent_run_id IS NULL AND COALESCE(agent_depth, 0) = 0
                   ORDER BY cardinality(seen) LIMIT 1",
                &[&owner],
            ).await? else {
                return Ok(None);
            };
            let target: Uuid = target.try_get(0).map_err(TransactionError::from)?;
            let closed_at: DateTime<Utc> = row.try_get(0).map_err(TransactionError::from)?;
            let sequence: Option<i32> = row.try_get(1).map_err(TransactionError::from)?;
            let task_ref = sequence.filter(|seq| *seq != 0).map_or_else(|| task.to_owned(), |seq| format!("#{seq}"));
            let closure_id = format!("{task}:{}", crate::model::isoformat(closed_at));
            let candidate = json!({"closure_id": closure_id, "task_id": task, "task_ref": task_ref, "changes_summary": summary});
            mutate_in(tx, target, MEMORY_KEYS, false, |variables| {
                ((), enqueue_review(variables, &candidate))
            }).await?;
            Ok(Some((target, closure_id)))
        })
        .await;
    let acknowledged = match result {
        Ok(Some((target, closure_id))) => {
            acknowledge_existing_review(pool, task, stamp, target, &closure_id).await
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    if acknowledged.is_err() {
        tracing::warn!(target: "gobby.tasks", %task, "could not queue close memory review");
    }
}

async fn acknowledge_existing_review(
    pool: &Pool,
    task: &str,
    stamp: &str,
    target: Uuid,
    closure_id: &str,
) -> Result<(), SessionVariableError> {
    let probe = json!([{"closure_id": closure_id}]);
    // Scan after enqueue commits. A concurrent reviewer commits its record before scanning queues.
    pool.fenced_transaction(None, async |tx| {
        if !lock_committed_close(tx, task, stamp).await? {
            return Ok(());
        }
        let Some(row) = tx
            .query_opt(
                "SELECT record FROM session_variables v
             CROSS JOIN LATERAL jsonb_array_elements(
               CASE jsonb_typeof(v.variables->'_memory_task_review_records')
                 WHEN 'array' THEN v.variables->'_memory_task_review_records' ELSE '[]'::jsonb END
             ) AS review(record)
             WHERE v.variables->'_memory_task_review_records' @> $1::jsonb
               AND record->>'closure_id' = $2 LIMIT 1",
                &[&probe, &closure_id],
            )
            .await?
        else {
            return Ok(());
        };
        let record: Value = row.try_get(0).map_err(TransactionError::from)?;
        mutate_in(tx, target, MEMORY_KEYS, false, |variables| {
            ((), acknowledge_review(variables, record, closure_id))
        })
        .await?;
        Ok(())
    })
    .await
}

fn acknowledge_review(variables: &mut Map<String, Value>, record: Value, closure_id: &str) -> bool {
    let Some(pending) = variables.get(PENDING_REVIEWS).and_then(Value::as_array) else {
        return false;
    };
    if !pending
        .iter()
        .any(|item| review_id(item) == Some(closure_id))
    {
        return false;
    }
    let is_pending = |item: &Value| {
        review_id(item).is_some_and(|id| pending.iter().any(|p| review_id(p) == Some(id)))
    };
    let records = variables
        .get(REVIEW_RECORDS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let (mut required, mut history): (Vec<_>, Vec<_>) = records
        .filter(|item| item.is_object() && review_id(item) != Some(closure_id))
        .cloned()
        .partition(is_pending);
    required.push(record);
    history.drain(..history.len().saturating_sub(50));
    history.extend(required);
    let complete = pending.iter().all(|item| {
        review_id(item).is_some_and(|id| history.iter().any(|held| review_id(held) == Some(id)))
    });
    variables.insert(REVIEW_RECORDS.to_owned(), Value::Array(history));
    if complete {
        variables.insert(REVIEW_DELIVERED.to_owned(), Value::Bool(true));
    }
    true
}

fn review_id(item: &Value) -> Option<&str> {
    item.get("closure_id").and_then(Value::as_str)
}

fn enqueue_review(variables: &mut Map<String, Value>, candidate: &Value) -> bool {
    let delivered = variables.get(REVIEW_DELIVERED) == Some(&Value::Bool(true));
    let mut pending: Vec<Value> = if delivered {
        Vec::new()
    } else {
        variables
            .get(PENDING_REVIEWS)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item.is_object())
            .cloned()
            .collect()
    };
    let duplicate = pending
        .iter()
        .chain(
            variables
                .get(REVIEW_RECORDS)
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        )
        .any(|item| item.get("closure_id") == candidate.get("closure_id"));
    if !duplicate {
        pending.push(candidate.clone());
        variables.insert(REVIEW_DELIVERED.to_owned(), Value::Bool(false));
    }
    let pending = Value::Array(pending);
    let changed = variables.get(PENDING_REVIEWS) != Some(&pending);
    variables.insert(PENDING_REVIEWS.to_owned(), pending);
    changed || !duplicate
}
