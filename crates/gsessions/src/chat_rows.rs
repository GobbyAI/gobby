//! Stored web chat sessions. Only the chat owner can revive a session or extend its approvals.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FromRow, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use uuid::Uuid;

use crate::approval_policy::normalize_stored_approval_key;
use crate::approved_tools::add_approved_tool_in;
use crate::events::StatusEffects;
use crate::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use crate::mutate::{StatusSink, dispatch_after_commit, status_transition};
use crate::register::web_chat_bootstrap_id;
use crate::store::SELECT_SESSIONS;

pub(crate) const WEB_CHAT_CLEARED: &str = "_web_chat_cleared";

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

/// Read the chat row and its raw stored clear marker in the same snapshot.
pub async fn read_for_prepare(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<(SessionRow, bool)>, TransactionError> {
    read_prepared(tx, session, project, false).await
}

async fn read_prepared(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    lock_row: bool,
) -> Result<Option<(SessionRow, bool)>, TransactionError> {
    let row_lock = if lock_row {
        "FOR NO KEY UPDATE OF s"
    } else {
        ""
    };
    let sql = format!(
        "SELECT chat.*, (v.variables -> $3::text) IS NOT NULL AS cleared
         FROM ({SELECT_SESSIONS} WHERE s.id = $1 AND s.project_id = $2
               AND s.session_type = 'web_chat' {row_lock}) chat
         LEFT JOIN session_variables v ON v.session_id = chat.id"
    );
    let row = tx
        .query_opt(&sql, &[&session, &project, &WEB_CHAT_CLEARED])
        .await?;
    row.map(|row| Ok((SessionRow::from_row(&row)?, row.try_get("cleared")?)))
        .transpose()
}

async fn lock_prepared(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<(SessionRow, bool)>, TransactionError> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: session,
    })
    .await?;
    read_prepared(tx, session, project, true).await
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

/// Clear approvals and pin the current provider id until the next activation.
pub async fn clear(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    sink: StatusSink,
) -> Result<bool, TransactionError> {
    let Some((row, marked)) = lock_prepared(tx, session, project).await? else {
        return Ok(false);
    };
    let status = match row.status.as_deref() {
        Some("deleted") | None => return Ok(false),
        Some(_) if marked => return Ok(true),
        Some("expired") => "expired",
        Some(_) => "completed",
    };
    let now = Utc::now();
    tx.execute(
        "INSERT INTO session_variables (session_id, variables, updated_at)
         VALUES ($1, jsonb_build_object($2::text, TRUE), $3)
         ON CONFLICT (session_id) DO UPDATE SET
             variables = (CASE WHEN jsonb_typeof(session_variables.variables) = 'object'
                          THEN session_variables.variables ELSE '{}'::jsonb END)
                         || EXCLUDED.variables,
             updated_at = EXCLUDED.updated_at",
        &[&session, &WEB_CHAT_CLEARED, &now],
    )
    .await?;
    tx.execute(
        "UPDATE sessions SET status = $2, approved_tools_json = NULL, updated_at = $3 WHERE id = $1",
        &[&session, &status, &now],
    )
    .await?;
    dispatch_chat_update(tx, sink, &row, project, status, now);
    Ok(true)
}

pub async fn activate(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    cleared_external_id: Option<&str>,
    sink: StatusSink,
) -> Result<bool, TransactionError> {
    let Some((mut row, marked)) = lock_prepared(tx, session, project).await? else {
        return Ok(false);
    };
    match row.status.as_deref() {
        None | Some("deleted") => return Ok(false),
        Some(_) if marked && cleared_external_id != Some(row.external_id.as_str()) => {
            return Ok(false);
        }
        Some("active") if !marked => return Ok(true),
        _ => {}
    }
    let now = Utc::now();
    if marked {
        tx.execute(
            "UPDATE session_variables SET variables = variables - $2::text, updated_at = $3
             WHERE session_id = $1",
            &[&session, &WEB_CHAT_CLEARED, &now],
        )
        .await?;
        row.external_id = web_chat_bootstrap_id();
        tx.execute(
            "UPDATE sessions SET status = 'active', updated_at = $2, external_id = $3 WHERE id = $1",
            &[&session, &now, &row.external_id],
        )
        .await?;
    } else {
        tx.execute(
            "UPDATE sessions SET status = 'active', updated_at = $2 WHERE id = $1",
            &[&session, &now],
        )
        .await?;
    }
    dispatch_chat_update(tx, sink, &row, project, "active", now);
    Ok(true)
}

fn dispatch_chat_update(
    tx: &Transaction<'_>,
    sink: StatusSink,
    row: &SessionRow,
    project_id: Uuid,
    status: &str,
    now: DateTime<Utc>,
) {
    dispatch_after_commit(
        tx,
        sink,
        StatusEffects {
            session_id: row.id,
            project_id,
            event: "session_updated",
            transition: (row.status.as_deref() != Some(status))
                .then(|| status_transition(row, status, now)),
        },
    );
}
