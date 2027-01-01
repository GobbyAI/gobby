//! Status, deletion and project moves of stored sessions, with effects that dispatch
//! only after the writing transaction commits.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_tasks::session_refs::{TASK_REFS_BY_SESSION, task_refs_from_rows};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::activity_pulse::next_pulse_order;
use crate::compact_continuation::confirmed_compact_wait;
use crate::events::{StatusEffects, StatusTransition};
use crate::model::{SessionRow, session_ref};
use crate::refs::python_uuid;
use crate::register::LIVE_STATUSES;
use crate::store::{SELECT_SESSIONS, session_row};

pub type StatusSink = Arc<dyn Fn(StatusEffects) + Send + Sync>;

/// The worker op that tells Python communications about a committed transition.
pub const STATUS_TRANSITION_OP: &str = "communications.session_status_transition";
const DELETE_SESSION_SQL: &str = "DELETE FROM sessions WHERE id = $1";

/// The variable Python writes when an expiry was only a guess about terminal ownership.
pub(crate) const CONTESTED_TERMINAL_EXPIRY: &str = "contested_terminal_expiry";

/// Python's `ALLOWED_SESSION_STATUSES`.
const ALLOWED_STATUSES: [&str; 13] = [
    "active",
    "awaiting_approval",
    "awaiting_handoff",
    "awaiting_input",
    "cancelled",
    "closed",
    "completed",
    "deleted",
    "expired",
    "idle",
    "interrupted",
    "paused",
    "waiting",
];

/// Python's session advisory locks, with its keys and priorities.
pub enum SessionLock<'a> {
    /// First registration of one external identity.
    Registration {
        external_id: &'a str,
        source: &'a str,
        session_type: &'a str,
    },
    /// Recovery of a session into this project.
    Recovery(Uuid),
    /// Sequence allocation in this project.
    Sequence(Uuid),
}

impl LockTarget for SessionLock<'_> {
    fn priority(&self) -> i32 {
        match self {
            Self::Registration { .. } => 600,
            Self::Recovery(_) => 700,
            Self::Sequence(_) => 750,
        }
    }

    fn keys(&self) -> Vec<String> {
        vec![match self {
            Self::Registration {
                external_id,
                source,
                session_type,
            } => format!("session_register:{external_id}|{source}|{session_type}"),
            Self::Recovery(project) => format!("session_recovery:{project}"),
            Self::Sequence(project) => format!("session_seq:{project}"),
        }]
    }
}

/// Publish each effect, then hand a status transition to the communications worker.
pub fn status_effect_sink(
    publish: StatusSink,
    invoke_worker: impl Fn(&'static str, serde_json::Value) + Send + Sync + 'static,
) -> StatusSink {
    Arc::new(move |effects: StatusEffects| {
        let transition = effects
            .transition
            .as_ref()
            .and_then(|transition| serde_json::to_value(transition).ok());
        publish(effects);
        if let Some(params) = transition {
            invoke_worker(STATUS_TRANSITION_OP, params);
        }
    })
}

/// Dispatch `effects` once the caller's transaction has committed.
pub(crate) fn dispatch_after_commit(
    transaction: &Transaction<'_>,
    sink: StatusSink,
    mut effects: StatusEffects,
) {
    if let Some(transition) = effects.transition.as_mut()
        && matches!(
            transition.status.as_str(),
            "expired" | "deleted" | "cancelled" | "closed" | "completed"
        )
    {
        // Capture the order before COMMIT lets a later revival acquire the row.
        transition.pulse_fence = Some(next_pulse_order());
    }
    transaction.after_commit(Box::new(move || {
        sink(effects);
        Ok(())
    }));
}

/// The presentation and routing data captured at a transition of `row`.
pub(crate) fn status_transition(
    row: &SessionRow,
    status: &str,
    transitioned_at: DateTime<Utc>,
) -> StatusTransition {
    StatusTransition {
        session_id: row.id,
        project_id: row.project_id,
        agent_run_id: row.agent_run_id,
        status: status.to_owned(),
        transitioned_at,
        seq_num: row.seq_num,
        source: row.source.clone(),
        session_ref: Some(session_ref(row)),
        pulse_fence: None,
    }
}

/// Python's `validate_session_status_transition`. Its `ValueError` is an HTTP 500.
pub(crate) fn validate_transition(current: Option<&str>, status: &str) -> Result<(), DomainError> {
    let refuse = |message: String| Err(DomainError::new(DomainErrorClass::Internal, message));
    if !ALLOWED_STATUSES.contains(&status) {
        return refuse(format!(
            "Invalid session status '{status}'. Must be one of: {}",
            ALLOWED_STATUSES.join(", ")
        ));
    }
    match current {
        Some(current @ ("expired" | "deleted")) if current != status => refuse(format!(
            "Cannot transition terminal session status from '{current}' to '{status}'"
        )),
        _ => Ok(()),
    }
}

/// Write in the caller's transaction and dispatch effects after it commits.
///
/// The variable lock comes before the session row lock, the order Python's variable
/// writers use. A caller that also holds an `attention_states` row takes it first.
/// The row lock admits foreign key checks, like the update that follows it.
pub async fn update_status_in(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    status: &str,
    transitioned_at: Option<DateTime<Utc>>,
    sink: StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    validate_transition(None, status)?;
    transaction
        .acquire_lock(&SessionVariableMutation { session_id })
        .await
        .map_err(DomainError::internal)?;
    let previous = transaction
        .query_opt(
            "SELECT status FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
            &[&session_id],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(previous) = previous else {
        return Ok(None);
    };
    let previous: Option<String> = previous.try_get(0).map_err(DomainError::internal)?;
    validate_transition(previous.as_deref(), status)?;
    if previous.as_deref() == Some("awaiting_handoff")
        && matches!(status, "idle" | "waiting" | "interrupted")
        && confirmed_compact_wait(transaction, session_id)
            .await
            .map_err(DomainError::internal)?
            .is_some()
    {
        return session_row(transaction, session_id)
            .await
            .map_err(DomainError::internal);
    }
    let now = Utc::now();
    transaction
        .execute(
            "UPDATE sessions SET status = $2, updated_at = $3 WHERE id = $1",
            &[&session_id, &status, &now],
        )
        .await
        .map_err(DomainError::internal)?;
    let changed = previous.as_deref() != Some(status);
    if changed {
        // A status change settles the contested expiry. A same-status rewrite settles
        // nothing, so its marker keeps shielding the session's claims.
        transaction
            .execute(
                "UPDATE session_variables SET variables = variables - $2::text, updated_at = $3
                 WHERE session_id = $1 AND jsonb_exists(variables, $2::text)",
                &[&session_id, &CONTESTED_TERMINAL_EXPIRY, &now],
            )
            .await
            .map_err(DomainError::internal)?;
    }
    let updated = session_row(transaction, session_id)
        .await
        .map_err(DomainError::internal)?;
    if let Some(row) = &updated {
        let effects = StatusEffects {
            session_id,
            project_id: row.project_id,
            event: if status == "expired" {
                "session_expired"
            } else {
                "session_updated"
            },
            transition: changed
                .then(|| status_transition(row, status, transitioned_at.unwrap_or(row.updated_at))),
        };
        dispatch_after_commit(transaction, sink, effects);
    }
    Ok(updated)
}

/// Session status applied when an agent run finishes.
pub enum RunSessionOutcome {
    Expired,
    Idle,
}

/// Transition a finished run's live sessions inside the caller's transaction.
///
/// The caller can already hold a session row lock. This path locks the matching
/// rows directly and leaves session variables untouched. The count includes an
/// already-idle session whose timestamp was refreshed.
pub async fn transition_run_sessions_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    outcome: RunSessionOutcome,
    sink: StatusSink,
) -> Result<u64, DomainError> {
    let status = match outcome {
        RunSessionOutcome::Expired => "expired",
        RunSessionOutcome::Idle => "idle",
    };
    run_sessions_in(tx, run_id, None, status, sink)
        .await
        .map_err(DomainError::internal)
}

/// The session state observed when a finished run's live sessions were selected.
pub struct RunSessionSnapshot {
    pub id: Uuid,
    pub status: String,
    pub updated_at: DateTime<Utc>,
}

/// Expire one live session of a finished run only if it still matches the selection.
pub async fn expire_run_session_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    session: &RunSessionSnapshot,
    sink: StatusSink,
) -> Result<u64, TransactionError> {
    run_sessions_in(tx, run_id, Some(session), "expired", sink).await
}

async fn run_sessions_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    only: Option<&RunSessionSnapshot>,
    status: &'static str,
    sink: StatusSink,
) -> Result<u64, TransactionError> {
    let now = Utc::now();
    let statement = format!(
        "WITH locked AS (
             {SELECT_SESSIONS}
             WHERE s.agent_run_id = $1 AND s.status = ANY($2)
               AND ($5::uuid IS NULL OR (s.id = $5 AND s.status = $6 AND s.updated_at = $7))
               AND ($3::text <> 'idle' OR s.status NOT IN ('paused', 'interrupted'))
             ORDER BY s.id FOR UPDATE OF s
         ), updated AS (
             UPDATE sessions s SET status = $3, updated_at = $4
             FROM locked WHERE s.id = locked.id
             RETURNING s.id
         )
         SELECT locked.* FROM locked JOIN updated USING (id)"
    );
    let previous: Vec<SessionRow> = tx
        .query_as(
            &statement,
            &[
                &run_id,
                &LIVE_STATUSES.as_slice(),
                &status,
                &now,
                &only.map(|session| session.id),
                &only.map(|session| session.status.as_str()),
                &only.map(|session| session.updated_at),
            ],
        )
        .await?;
    let count = previous.len() as u64;
    for row in previous {
        if row.status.as_deref() != Some(status) {
            dispatch_after_commit(
                tx,
                Arc::clone(&sink),
                StatusEffects {
                    session_id: row.id,
                    project_id: row.project_id,
                    event: "",
                    transition: Some(status_transition(&row, status, now)),
                },
            );
        }
    }
    Ok(count)
}

pub(crate) struct StatusMutationError(pub(crate) DomainError);

impl From<DomainError> for StatusMutationError {
    fn from(error: DomainError) -> Self {
        Self(error)
    }
}

impl From<TransactionError> for StatusMutationError {
    fn from(error: TransactionError) -> Self {
        Self(DomainError::internal(error))
    }
}

pub(crate) async fn update_status(
    pool: &gobby_core::postgres_pool::Pool,
    session_id: Uuid,
    status: &str,
    sink: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    pool.transaction(None, async |tx| {
        update_status_in(tx, session_id, status, None, sink.clone())
            .await
            .map_err(StatusMutationError)
    })
    .await
    .map_err(|error| error.0)
}

/// The durable references that block a delete, as Python names them.
pub(crate) async fn blocking_references(
    transaction: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Vec<String>, TransactionError> {
    let ids = [session_id];
    let rows = transaction
        .query(TASK_REFS_BY_SESSION, &[&ids.as_slice()])
        .await?;
    let refs = task_refs_from_rows(&ids, &rows)?
        .remove(&session_id)
        .unwrap_or_default();
    let mut names = Vec::new();
    for (role, numbers) in [
        ("claimed", refs.claimed),
        ("created", refs.created),
        ("closed", refs.closed),
    ] {
        if !numbers.is_empty() {
            let numbers: Vec<String> = numbers.iter().map(|seq| format!("#{seq}")).collect();
            names.push(format!("{role} tasks {}", numbers.join(", ")));
        }
    }
    // The pinned schema has no pending_approvals table, so Python's check of it is skipped.
    for (statement, label) in [
        (
            "SELECT 1 FROM sessions WHERE parent_session_id = $1 LIMIT 1",
            "child sessions",
        ),
        (
            "SELECT 1 FROM agent_runs WHERE parent_session_id = $1
             OR child_session_id = $1 OR claimed_session_id = $1 LIMIT 1",
            "agent runs",
        ),
        (
            "SELECT 1 FROM workflow_audit_log WHERE session_id = $1 LIMIT 1",
            "workflow audit entries",
        ),
    ] {
        if transaction
            .query_opt(statement, &[&session_id])
            .await?
            .is_some()
        {
            names.push(label.to_owned());
        }
    }
    Ok(names)
}

/// Delete through the storage API and dispatch the deletion only after commit.
///
/// PostgreSQL applies the cascades and null-outs of the remaining references.
pub async fn delete_session_in(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    sink: StatusSink,
) -> Result<bool, DomainError> {
    let Some(row) = session_row(transaction, session_id)
        .await
        .map_err(DomainError::internal)?
    else {
        return Ok(false);
    };
    delete_session_row_in(transaction, &row, sink).await
}

/// Check retained references and delete the just-read session through the storage API.
pub(crate) async fn delete_session_row_in(
    transaction: &Transaction<'_>,
    row: &SessionRow,
    sink: StatusSink,
) -> Result<bool, DomainError> {
    let session_id = row.id;
    let blocking = blocking_references(transaction, session_id)
        .await
        .map_err(DomainError::internal)?;
    if !blocking.is_empty() {
        return Err(DomainError::new(
            DomainErrorClass::Conflict,
            format!(
                "Cannot delete session {session_id}: retained references: {}. \
                 Release or reassign them before deleting the session.",
                blocking.join("; ")
            ),
        ));
    }
    delete_row_in(transaction, row, sink)
        .await
        .map_err(DomainError::internal)
}

/// The result of deleting a session for provider lifecycle cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeleteOutcome {
    Deleted,
    Missing,
    Referenced,
}

/// Delete a session while keeping a retained session available for expiry.
/// A foreign key can block deletion after preflight. Its statement rolls back
/// to a savepoint so the caller can expire the session in the same transaction.
pub async fn delete_session_for_lifecycle_in(
    transaction: &mut Transaction<'_>,
    session_id: Uuid,
    sink: StatusSink,
) -> Result<SessionDeleteOutcome, DomainError> {
    let Some(row) = session_row(transaction, session_id)
        .await
        .map_err(DomainError::internal)?
    else {
        return Ok(SessionDeleteOutcome::Missing);
    };
    if !blocking_references(transaction, session_id)
        .await
        .map_err(DomainError::internal)?
        .is_empty()
    {
        return Ok(SessionDeleteOutcome::Referenced);
    }

    let deleted = transaction
        .with_savepoint(async |savepoint| {
            savepoint.execute(DELETE_SESSION_SQL, &[&session_id]).await
        })
        .await
        .map_err(DomainError::internal)?;
    match deleted {
        Ok(0) => Ok(SessionDeleteOutcome::Missing),
        Ok(_) => {
            publish_session_deleted(transaction, &row, sink);
            Ok(SessionDeleteOutcome::Deleted)
        }
        Err(TransactionError::Server(error))
            if error.code() == Some(&SqlState::FOREIGN_KEY_VIOLATION) =>
        {
            Ok(SessionDeleteOutcome::Referenced)
        }
        Err(error) => Err(DomainError::internal(error)),
    }
}

pub(crate) async fn delete_row_in(
    transaction: &Transaction<'_>,
    row: &SessionRow,
    sink: StatusSink,
) -> Result<bool, TransactionError> {
    let deleted = transaction.execute(DELETE_SESSION_SQL, &[&row.id]).await?;
    if deleted == 0 {
        return Ok(false);
    }
    publish_session_deleted(transaction, row, sink);
    Ok(true)
}

fn publish_session_deleted(transaction: &Transaction<'_>, row: &SessionRow, sink: StatusSink) {
    let effects = StatusEffects {
        session_id: row.id,
        project_id: row.project_id,
        event: "session_deleted",
        transition: Some(status_transition(row, "deleted", Utc::now())),
    };
    dispatch_after_commit(transaction, sink, effects);
}

/// Read the next project session number while holding its sequence lock through commit.
pub async fn allocate_sequence(
    transaction: &Transaction<'_>,
    project_id: Uuid,
) -> Result<i32, TransactionError> {
    transaction
        .acquire_lock(&SessionLock::Sequence(project_id))
        .await?;
    let row = transaction
        .query_one(
            "SELECT COALESCE(MAX(seq_num), 0) + 1 FROM sessions WHERE project_id = $1",
            &[&project_id],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// Python's `move_to_project`: the moved row takes the destination's next sequence
/// number, and a row already there is returned unchanged.
pub(crate) async fn move_to_project(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    project_id: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    transaction
        .acquire_lock(&SessionLock::Sequence(project_id))
        .await?;
    let existing = session_row(transaction, session_id).await?;
    if existing
        .as_ref()
        .is_none_or(|row| row.project_id == project_id)
    {
        return Ok(existing);
    }
    let sequence = allocate_sequence(transaction, project_id).await?;
    transaction
        .execute(
            "UPDATE sessions SET project_id = $2, seq_num = $3, updated_at = $4 WHERE id = $1",
            &[&session_id, &project_id, &sequence, &Utc::now()],
        )
        .await?;
    session_row(transaction, session_id).await
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BulkMoveResult {
    pub moved_ids: Vec<Uuid>,
    pub errors: Vec<String>,
}

/// Move each input session independently and publish successful moves in input order.
///
/// Each session has its own transaction, because a failed statement ends the one it ran in.
pub async fn bulk_move_sessions(
    pool: &Pool,
    target_project_id: Uuid,
    session_ids: &[String],
    sink: StatusSink,
) -> Result<BulkMoveResult, DomainError> {
    let mut result = BulkMoveResult::default();
    for requested in session_ids {
        let Some(session_id) = python_uuid(requested) else {
            result.errors.push(format!("Session {requested} not found"));
            continue;
        };
        let moved = pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let moved = move_to_project(tx, session_id, target_project_id).await?;
                if moved.is_some() {
                    let effects = StatusEffects {
                        session_id,
                        project_id: target_project_id,
                        event: "session_updated",
                        transition: None,
                    };
                    dispatch_after_commit(tx, Arc::clone(&sink), effects);
                }
                Ok(moved)
            })
            .await;
        match moved {
            Ok(Some(_)) => result.moved_ids.push(session_id),
            Ok(None) => result.errors.push(format!("Session {requested} not found")),
            Err(error) => result.errors.push(format!(
                "Failed to move {requested}: {}",
                python_error_text(&error)
            )),
        }
    }
    Ok(result)
}

/// The text of Python's `str(error)`: psycopg prints a server error as libpq does, with
/// its detail, hint and context lines.
pub(crate) fn python_error_text(error: &TransactionError) -> String {
    let TransactionError::Server(source) = error else {
        return error.to_string();
    };
    let Some(server) = source.as_db_error() else {
        return error.to_string();
    };
    let mut text = server.message().to_owned();
    for (label, part) in [
        ("DETAIL", server.detail()),
        ("HINT", server.hint()),
        ("CONTEXT", server.where_()),
    ] {
        if let Some(part) = part {
            text.push_str(&format!("\n{label}:  {part}"));
        }
    }
    text
}
