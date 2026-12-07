//! Task escalation, de-escalation and reopen (src/gobby/storage/tasks/_transitions.py:379-456,
//! src/gobby/storage/tasks/_de_escalation.py:11-31). The HTTP routes stay on Python.

use gobby_core::postgres_pool::Pool;
use serde_json::Value;

use super::WriteError;

/// Escalate an open, unescalated task and drop its claim. Returns the committed task row.
pub async fn escalate_task(
    pool: &Pool,
    task_id: &str,
    reason: &str,
    validation_override_reason: Option<&str>,
) -> Result<Value, WriteError> {
    let _ = (pool, task_id, reason, validation_override_reason);
    Err(WriteError::NotImplemented("escalate_task"))
}

/// Clear an escalation, noting `reason` in the description; the claim is kept.
pub async fn de_escalate_task(
    pool: &Pool,
    task_id: &str,
    reason: &str,
) -> Result<Value, WriteError> {
    let _ = (pool, task_id, reason);
    Err(WriteError::NotImplemented("de_escalate_task"))
}

/// Reopen a closed, escalated or claimed task and its closed ancestors in one transaction.
pub async fn reopen_task(
    pool: &Pool,
    task_id: &str,
    reason: Option<&str>,
) -> Result<Value, WriteError> {
    let _ = (pool, task_id, reason);
    Err(WriteError::NotImplemented("reopen_task"))
}
