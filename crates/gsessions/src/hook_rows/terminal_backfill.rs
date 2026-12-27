//! Merging hook-reported terminal context into a session row.

use chrono::Utc;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{BACKFILL_TERMINAL_CONTEXT, HookRows, Row, RowEffect};
use crate::model::{SessionRow, terminal_context};

impl HookRows<'_> {
    /// Merge `context` into the session inside the caller's transaction, against the
    /// row the caller already locked. The caller's rollback undoes it.
    pub async fn backfill_terminal_context_in(
        &self,
        tx: &Transaction<'_>,
        session_id: Uuid,
        context: &Map<String, Value>,
        locked: &SessionRow,
    ) -> Result<Option<SessionRow>, TransactionError> {
        let Some(patch) = terminal_backfill(Some(context), locked) else {
            return Ok(Some(locked.clone()));
        };
        self.change_row_in(
            tx,
            session_id,
            BACKFILL_TERMINAL_CONTEXT,
            &[&session_id, &patch, &Utc::now()],
            RowEffect::Notify,
        )
        .await
    }

    /// Store `context` as the session's whole terminal context inside the caller's
    /// transaction, so keys it does not hold are gone. The caller already locked the row.
    pub async fn replace_terminal_context_in(
        &self,
        tx: &Transaction<'_>,
        session_id: Uuid,
        context: &Map<String, Value>,
    ) -> Result<Option<SessionRow>, TransactionError> {
        self.change_row_in(
            tx,
            session_id,
            "UPDATE sessions SET terminal_context = $2, updated_at = $3 WHERE id = $1",
            &[&session_id, &Value::Object(context.clone()), &Utc::now()],
            RowEffect::Notify,
        )
        .await
    }

    pub async fn settle_terminal_context(
        &self,
        session_id: Uuid,
        context: &Map<String, Value>,
        marker_key: &str,
        pending: &str,
    ) -> Row {
        self.change_row(
            session_id,
            "UPDATE sessions SET terminal_context = COALESCE(terminal_context, '{}'::jsonb) || $2,
                updated_at = $3 WHERE id = $1 AND terminal_context ->> $4::text = $5
                AND terminal_context ->> 'parent_pid' IS NULL",
            &[
                &session_id,
                &Value::Object(terminal_fields(context)),
                &Utc::now(),
                &marker_key,
                &pending,
            ],
            RowEffect::NotifyOnWrite,
        )
        .await
    }
}

/// The non-null incoming keys as one patch, or `None` when the row already holds them.
pub(super) fn terminal_backfill(
    context: Option<&Map<String, Value>>,
    current: &SessionRow,
) -> Option<Value> {
    let incoming = terminal_fields(context.into_iter().flatten());
    let stored = terminal_context(current.terminal_context.as_ref());
    incoming
        .iter()
        .any(|(key, value)| stored.as_ref().and_then(|ctx| ctx.get(key)) != Some(value))
        .then_some(Value::Object(incoming))
}

fn terminal_fields<'a>(
    incoming: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> Map<String, Value> {
    incoming
        .into_iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
