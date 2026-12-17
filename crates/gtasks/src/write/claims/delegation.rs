//! Durable task delegation to another live session (`storage/tasks/_delegation.py`).
//!
//! One transaction, as Python's: the task row is locked FOR UPDATE, then the filer, caller and
//! receiving sessions are read, so every check runs against the task the update commits over
//! and the sessions as committed once the lock is held. Python reads the sessions in its
//! locking statement, which after a lock wait keeps their state from before the wait. No other
//! lock is taken: the write reads no claim grant, so it needs none of the claim transitions'
//! session-variable locks.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::super::sweep::LIVE_STATUSES;
use super::{WriteError, column};

/// `TERMINAL_SESSION_STATUSES` (`storage/sessions/_constants.py:59`); Python also counts a
/// `closed` filer as ended.
const ENDED_FILER_STATUSES: &[&str] = &["expired", "deleted", "closed"];

/// A delegation request by the verified caller.
pub(crate) struct TaskDelegation<'a> {
    pub task_id: Uuid,
    pub caller: Uuid,
    pub target: Uuid,
    pub reason: &'a str,
}

/// The stored delegation.
pub(crate) struct Delegated {
    pub task_id: Uuid,
    pub delegated_to: Uuid,
    pub delegated_by: Uuid,
    pub reason: String,
    pub delegated_at: DateTime<Utc>,
}

/// Record a delegation by the filer, or by the current receiver after the filer ended. Each
/// refusal is [`WriteError::Invalid`] with Python's text and writes nothing.
pub(crate) async fn delegate_task(
    pool: &Pool,
    delegation: &TaskDelegation<'_>,
) -> Result<Delegated, WriteError> {
    let reason = crate::targets::strip(delegation.reason);
    if reason.is_empty() {
        return Err(invalid("Delegation reason is required"));
    }
    if delegation.caller == delegation.target {
        return Err(invalid("Cannot delegate a task to self"));
    }
    pool.transaction(None, async |tx| {
        let Some(task) = tx
            .query_opt(
                "SELECT created_in_session_id, project_id, claimed_by_session_id,
                        closed_at IS NOT NULL, delegated_to_session_id
                 FROM tasks WHERE id = $1 FOR UPDATE",
                &[&delegation.task_id],
            )
            .await?
        else {
            return Err(invalid("Task not found"));
        };
        let filer: Option<Uuid> = column(&task, 0)?;
        let project: Option<Uuid> = column(&task, 1)?;
        let claimed: Option<Uuid> = column(&task, 2)?;
        let closed: bool = column(&task, 3)?;
        let receiver: Option<Uuid> = column(&task, 4)?;
        // A separate statement, so the sessions are read as committed when the lock is held:
        // a statement that waited for the lock rechecks only the locked row, and joined
        // session rows would keep the state from before the wait.
        let sessions = tx
            .query_one(
                "SELECT filer.status, actor.status, actor.project_id,
                        target.status, target.project_id
                 FROM (SELECT 1) AS one
                 LEFT JOIN sessions filer ON filer.id = $1
                 LEFT JOIN sessions actor ON actor.id = $2
                 LEFT JOIN sessions target ON target.id = $3",
                &[&filer, &delegation.caller, &delegation.target],
            )
            .await?;
        let filer_status: Option<String> = column(&sessions, 0)?;
        let actor_status: Option<String> = column(&sessions, 1)?;
        let actor_project: Option<Uuid> = column(&sessions, 2)?;
        let target_status: Option<String> = column(&sessions, 3)?;
        let target_project: Option<Uuid> = column(&sessions, 4)?;
        let is_filer = filer == Some(delegation.caller);
        let is_receiver_after_filer_ended = receiver == Some(delegation.caller)
            && in_set(filer_status.as_deref(), ENDED_FILER_STATUSES)
            && in_set(actor_status.as_deref(), LIVE_STATUSES)
            && actor_project == project;
        if !(is_filer || is_receiver_after_filer_ended) {
            return Err(invalid(
                "Only the session that filed the task or its current receiver after the filer \
                 ended may delegate it",
            ));
        }
        if closed || claimed.is_some() {
            return Err(invalid("Only an open, unclaimed task may be delegated"));
        }
        if !in_set(target_status.as_deref(), LIVE_STATUSES) {
            return Err(invalid("Delegation requires a live receiving session"));
        }
        if target_project != project {
            return Err(invalid(
                "The receiving session must belong to the task project",
            ));
        }
        let updated = tx
            .query_one(
                "UPDATE tasks
                 SET delegated_to_session_id = $1, delegated_by_session_id = $2,
                     delegation_reason = $3, delegated_at = now(), updated_at = now()
                 WHERE id = $4
                 RETURNING delegated_to_session_id, delegated_by_session_id, delegation_reason,
                           delegated_at",
                &[
                    &delegation.target,
                    &delegation.caller,
                    &reason,
                    &delegation.task_id,
                ],
            )
            .await?;
        Ok(Delegated {
            task_id: delegation.task_id,
            delegated_to: column(&updated, 0)?,
            delegated_by: column(&updated, 1)?,
            reason: column(&updated, 2)?,
            delegated_at: column(&updated, 3)?,
        })
    })
    .await
}

fn in_set(status: Option<&str>, set: &[&str]) -> bool {
    status.is_some_and(|status| set.contains(&status))
}

fn invalid(message: &str) -> WriteError {
    WriteError::Invalid(message.to_owned())
}
