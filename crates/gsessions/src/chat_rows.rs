//! Stored web chat sessions. Only the chat owner can revive a session or extend its approvals.

use chrono::Utc;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use uuid::Uuid;

use crate::approval_policy::normalize_stored_approval_key;
use crate::approved_tools::add_approved_tool_in;
use crate::events::StatusEffects;
use crate::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use crate::mutate::{StatusSink, dispatch_after_commit, status_transition};
use crate::store::SELECT_SESSIONS;

pub async fn read(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    let sql = format!(
        "{SELECT_SESSIONS} WHERE s.id = $1 AND s.project_id = $2 AND s.session_type = 'web_chat'"
    );
    tx.query_opt_as(&sql, &[&session, &project]).await
}

/// Read the chat row for preparation. The marker bit is inert until Clear is wired.
pub async fn read_for_prepare(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<(SessionRow, bool)>, TransactionError> {
    Ok(read(tx, session, project).await?.map(|row| (row, false)))
}

/// Lock the current web-chat row for a turn's storage operation.
/// The caller must also verify that the live session and turn still own the write.
pub async fn lock_turn_row(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    provider: &str,
) -> Result<Option<SessionRow>, TransactionError> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: session,
    })
    .await?;
    let sql = format!(
        "{SELECT_SESSIONS} WHERE s.id = $1 AND s.project_id = $2 \
         AND s.session_type = 'web_chat' AND s.source = $3 FOR NO KEY UPDATE OF s"
    );
    let row: Option<SessionRow> = tx
        .query_opt_as(&sql, &[&session, &project, &provider])
        .await?;
    Ok(row.filter(|row| {
        row.status
            .as_deref()
            .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
    }))
}

async fn locked_status(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<String>, TransactionError> {
    let row = tx.query_opt(
        "SELECT status FROM sessions WHERE id = $1 AND project_id = $2 AND session_type = 'web_chat' FOR UPDATE",
        &[&session, &project],
    ).await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?.flatten())
}

pub async fn approve(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    key: &str,
) -> Result<bool, TransactionError> {
    let Some(status) = locked_status(tx, session, project).await? else {
        return Ok(false);
    };
    if matches!(
        status.as_str(),
        "expired" | "deleted" | "cancelled" | "closed" | "completed"
    ) {
        return Ok(false);
    }
    add_approved_tool_in(tx, session, key, &|stored| {
        Some(normalize_stored_approval_key(stored)).filter(|key| !key.is_empty())
    })
    .await?;
    Ok(true)
}

/// Storage entry point for Clear. It refuses until marker writes are implemented.
pub async fn clear(
    _tx: &Transaction<'_>,
    _session: Uuid,
    _project: Uuid,
    _sink: StatusSink,
) -> Result<bool, TransactionError> {
    Ok(false)
}

pub async fn activate(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    _cleared_external_id: Option<&str>,
    sink: StatusSink,
) -> Result<bool, TransactionError> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: session,
    })
    .await?;
    match locked_status(tx, session, project).await?.as_deref() {
        None | Some("deleted") => return Ok(false),
        Some("active") => return Ok(true),
        _ => {}
    }
    let now = Utc::now();
    tx.execute(
        "UPDATE sessions SET status = 'active', updated_at = $2 WHERE id = $1",
        &[&session, &now],
    )
    .await?;
    let Some(row) = read(tx, session, project).await? else {
        return Ok(false);
    };
    dispatch_after_commit(
        tx,
        sink,
        StatusEffects {
            session_id: session,
            project_id: project,
            event: "session_updated",
            transition: Some(status_transition(&row, "active", now)),
        },
    );
    Ok(true)
}
