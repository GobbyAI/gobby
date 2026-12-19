//! Task escalation, de-escalation and reopen (src/gobby/storage/tasks/_transitions.py:379-456,
//! src/gobby/storage/tasks/_de_escalation.py:11-31). The HTTP routes stay on Python.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::{SessionVariableMutation, mutate_in};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{WriteError, column, task_json};

/// `_MAX_ANCESTOR_DEPTH` (_transitions.py:38).
const MAX_ANCESTOR_DEPTH: usize = 100;

/// Escalate an open, unescalated task and drop its claim. Returns the committed task row.
/// Like Python, the prior owner's session projection is left as it was.
pub async fn escalate_task(
    pool: &Pool,
    task_id: &str,
    reason: &str,
    validation_override_reason: Option<&str>,
) -> Result<Value, WriteError> {
    pool.transaction(None, async |tx| {
        escalate_in(tx, task_id, reason, validation_override_reason).await?;
        task_json(tx, task_id).await
    })
    .await
}

/// [`escalate_task`] inside the caller's transaction.
pub(crate) async fn escalate_in(
    tx: &Transaction<'_>,
    task_id: &str,
    reason: &str,
    validation_override_reason: Option<&str>,
) -> Result<(), WriteError> {
    let updated = tx
        .execute(
            "UPDATE tasks SET claimed_by_session_id = NULL, escalated_at = now(),
                 escalation_reason = $2, is_escalated = TRUE,
                 validation_override_reason = COALESCE($3, validation_override_reason),
                 updated_at = now()
             WHERE id = $1::text::uuid AND closed_at IS NULL AND escalated_at IS NULL",
            &[&task_id, &reason, &validation_override_reason],
        )
        .await?;
    if updated > 0 {
        return Ok(());
    }
    // _transitions.py:447-454.
    let row = tx
        .query_opt(
            "SELECT is_escalated IS TRUE OR escalated_at IS NOT NULL,
                    closed_at IS NOT NULL
             FROM tasks WHERE id = $1::text::uuid",
            &[&task_id],
        )
        .await?
        .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
    let escalated: bool = column(&row, 0)?;
    let closed: bool = column(&row, 1)?;
    Err(if escalated {
        WriteError::AlreadyEscalated(task_id.to_owned())
    } else if closed {
        WriteError::Invalid(format!("Cannot escalate task {task_id}: task is closed."))
    } else {
        // Python's RuntimeError: a concurrent reopen between the two statements.
        WriteError::Invalid(format!(
            "Task {task_id} escalation failed without a conflicting transition"
        ))
    })
}

/// Clear an escalation, noting `reason` in the description; the claim is kept.
pub async fn de_escalate_task(
    pool: &Pool,
    task_id: &str,
    reason: &str,
) -> Result<Value, WriteError> {
    pool.transaction(None, async |tx| {
        de_escalate_in(tx, task_id, reason).await?;
        task_json(tx, task_id).await
    })
    .await
}

/// [`de_escalate_task`] inside the caller's transaction.
pub(crate) async fn de_escalate_in(
    tx: &Transaction<'_>,
    task_id: &str,
    reason: &str,
) -> Result<(), WriteError> {
    let row = tx
        .query_opt(
            "SELECT description, is_escalated IS TRUE OR escalated_at IS NOT NULL
             FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&task_id],
        )
        .await?
        .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
    let description: Option<String> = column(&row, 0)?;
    let escalated: bool = column(&row, 1)?;
    if !escalated {
        return Err(WriteError::Invalid(format!(
            "Task {task_id} is not escalated"
        )));
    }
    let note = format!("De-escalated: {reason}");
    let description = match description.filter(|text| !text.is_empty()) {
        Some(text) => format!("{text}\n\n{note}"),
        None => note,
    };
    tx.execute(
        "UPDATE tasks SET description = $2, escalated_at = NULL, escalation_reason = NULL,
             is_escalated = FALSE, updated_at = now()
         WHERE id = $1::text::uuid",
        &[&task_id, &description],
    )
    .await?;
    Ok(())
}

/// Reopen a closed, escalated or claimed task and its closed ancestors in one transaction
/// (Python commits them in two), then withdraw the task's queued memory reviews.
pub async fn reopen_task(
    pool: &Pool,
    task_id: &str,
    reason: Option<&str>,
) -> Result<Value, WriteError> {
    let task = pool
        .transaction(None, async |tx| reopen_in(tx, task_id, reason, None).await)
        .await?;
    withdraw_memory_reviews(pool, task_id).await;
    Ok(task)
}

/// The reopen inside the caller's transaction; the caller withdraws memory reviews after commit.
/// `closed_ancestors` is a scope [`lock_closed_ancestors`] already locked in this transaction
/// under the task's row lock; with `None` the walk runs here, once the reopen is admitted.
pub(super) async fn reopen_in(
    tx: &Transaction<'_>,
    task_id: &str,
    reason: Option<&str>,
    closed_ancestors: Option<&[Uuid]>,
) -> Result<Value, WriteError> {
    let row = tx
        .query_opt(
            "SELECT seq_num, description,
                            closed_at IS NOT NULL
                              OR is_escalated IS TRUE OR escalated_at IS NOT NULL
                              OR claimed_by_session_id IS NOT NULL,
                            EXISTS (SELECT 1 FROM task_dispatch_mutex m WHERE m.task_id = t.id
                                    AND (m.lease_until IS NULL OR m.lease_until >= now()))
                              OR EXISTS (SELECT 1 FROM agent_runs r WHERE r.task_id = t.id
                                         AND r.status IN ('queued', 'running', 'pending'))
                     FROM tasks t WHERE t.id = $1::text::uuid FOR UPDATE",
            &[&task_id],
        )
        .await?
        .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
    let seq: Option<i32> = column(&row, 0)?;
    let description: Option<String> = column(&row, 1)?;
    let reopenable: bool = column(&row, 2)?;
    let active: bool = column(&row, 3)?;
    let reference = match seq {
        Some(seq) if seq != 0 => format!("#{seq}"),
        _ => task_id.to_owned(),
    };
    if active {
        return Err(WriteError::Invalid(format!(
            "Task {reference} has an active agent run or dispatch lease; stop it before \
                     reopening it."
        )));
    }
    if !reopenable {
        return Err(WriteError::Invalid(format!(
            "Task {reference} is already open"
        )));
    }
    let description = reason.filter(|reason| !reason.is_empty()).map(|reason| {
        format!(
            "{}\n\n[Reopened: {reason}]",
            description.unwrap_or_default()
        )
    });
    tx.execute(
        "UPDATE tasks SET description = COALESCE($2, description),
                     claimed_by_session_id = NULL, closed_reason = NULL, closed_at = NULL,
                     closed_in_session_id = NULL, closed_commit_sha = NULL, escalated_at = NULL,
                     escalation_reason = NULL, is_escalated = FALSE, updated_at = now()
                 WHERE id = $1::text::uuid",
        &[&task_id, &description],
    )
    .await?;
    let walked;
    let closed_ancestors = match closed_ancestors {
        Some(held) => held,
        None => {
            walked = lock_closed_ancestors(tx, task_id).await?;
            &walked
        }
    };
    for ancestor in closed_ancestors {
        // Python stamps each row as it writes it, so an ancestor is later than the task, whose
        // now() is the transaction's start.
        tx.execute(
            "UPDATE tasks SET closed_at = NULL, closed_reason = NULL,
                         closed_in_session_id = NULL, closed_commit_sha = NULL,
                         updated_at = clock_timestamp()
                     WHERE id = $1",
            &[&ancestor],
        )
        .await?;
    }
    task_json(tx, task_id).await
}

/// The task's closed ancestors, nearest first: reopen_closed_ancestors_in_txn's walk
/// (_transitions.py:80-123). The caller holds the task's row, and every ancestor is locked
/// FOR UPDATE before its own parent and closure are read, so the chain and the returned scope
/// cannot change until the transaction ends. Python reads parents unlocked and locks only the
/// closed ancestors.
pub(super) async fn lock_closed_ancestors(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Vec<Uuid>, WriteError> {
    let mut parent: Option<Uuid> = column(
        &tx.query_one(
            "SELECT parent_task_id FROM tasks WHERE id = $1::text::uuid",
            &[&task_id],
        )
        .await?,
        0,
    )?;
    let mut closed = Vec::new();
    for _ in 0..MAX_ANCESTOR_DEPTH {
        let Some(ancestor) = parent else { break };
        let Some(row) = tx
            .query_opt(
                "SELECT parent_task_id, closed_at IS NOT NULL FROM tasks WHERE id = $1 FOR UPDATE",
                &[&ancestor],
            )
            .await?
        else {
            break;
        };
        parent = column(&row, 0)?;
        if column::<bool>(&row, 1)? {
            closed.push(ancestor);
        }
    }
    Ok(closed)
}

/// The keys `withdraw_memory_reviews` declares (src/gobby/workflows/state_manager.py:297-338).
const MEMORY_REVIEW_KEYS: &[&str] = &[
    "_memory_pending_task_reviews",
    "_memory_task_review_records",
    "_memory_review_stop_delivered",
];

/// Retire the reopened task's queued memory review on every session, after the reopen
/// committed. A failure is logged and never undoes the reopen.
pub(super) async fn withdraw_memory_reviews(pool: &Pool, task_id: &str) {
    let withdrawn = async {
        let probe = json!([{ "task_id": task_id }]);
        let sessions: Vec<Uuid> = pool
            .transaction(None, async |tx| {
                tx.query(
                    "SELECT session_id FROM session_variables
                     WHERE variables -> '_memory_pending_task_reviews' @> $1",
                    &[&probe],
                )
                .await?
                .iter()
                .map(|row| column(row, 0))
                .collect::<Result<_, WriteError>>()
            })
            .await?;
        for session_id in sessions {
            let lock = SessionVariableMutation { session_id };
            pool.transaction(Some(&lock), async |tx| {
                mutate_in(tx, session_id, MEMORY_REVIEW_KEYS, false, |variables| {
                    ((), withdraw_review(variables, task_id))
                })
                .await
                .map_err(WriteError::from)
            })
            .await?;
        }
        Ok::<_, WriteError>(())
    };
    if let Err(error) = withdrawn.await {
        tracing::warn!(
            target: "gobby.tasks",
            "Failed to withdraw memory review for task {task_id}: {error}"
        );
    }
}

/// The `withdraw` mutation of `withdraw_memory_reviews`, with
/// `pending_memory_reviews_complete` (src/gobby/workflows/memory_review_conditions.py:115-129).
fn withdraw_review(variables: &mut Map<String, Value>, task_id: &str) -> bool {
    let Some(Value::Array(stored)) = variables.get("_memory_pending_task_reviews") else {
        return false;
    };
    let pending: Vec<Value> = stored
        .iter()
        .filter(|item| item.get("task_id").and_then(Value::as_str) != Some(task_id))
        .cloned()
        .collect();
    if pending.len() == stored.len() {
        return false;
    }
    let complete = match variables.get("_memory_task_review_records") {
        Some(Value::Array(reviewed)) if !pending.is_empty() => {
            let reviewed: Vec<&Value> = reviewed
                .iter()
                .filter_map(|item| {
                    item.as_object()
                        .map(|item| item.get("closure_id").unwrap_or(&Value::Null))
                })
                .collect();
            pending.iter().all(|item| {
                item.as_object().is_some_and(|item| {
                    reviewed.contains(&item.get("closure_id").unwrap_or(&Value::Null))
                })
            })
        }
        _ => false,
    };
    variables.insert("_memory_pending_task_reviews".into(), Value::Array(pending));
    if complete {
        variables.insert("_memory_review_stop_delivered".into(), Value::Bool(true));
    }
    true
}
