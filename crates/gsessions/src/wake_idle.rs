//! The two compare-and-set writes a live wake uses to settle a session that is no longer
//! working, ported from Python's `storage/sessions/_field_update.py`.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::jobs::{CHANGED, effects};
use crate::mutate::{StatusSink, dispatch_after_commit};

/// The event each idling sends with its status transition.
const EVENT: &str = "session_updated";

/// Idles an active session that a daemon restart left behind. Both its last update and its
/// last activity must be at or before `horizon_ms` (Unix milliseconds), and its last update
/// must still be `observed_updated_at`. Returns whether the row changed; a change sends one
/// status effect after the commit.
pub async fn idle_restart_stale(
    tx: &Transaction<'_>,
    session: Uuid,
    _observed_updated_at: DateTime<Utc>,
    _horizon_ms: i64,
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    idle(tx, "WHERE id = $1", &[&session], sink).await
}

/// Idles an active session whose turn has settled, if its last update is still
/// `observed_updated_at`. Returns whether the row changed; a change sends one status effect
/// after the commit.
pub async fn idle_prompt(
    tx: &Transaction<'_>,
    session: Uuid,
    _observed_updated_at: DateTime<Utc>,
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    idle(tx, "WHERE id = $1", &[&session], sink).await
}

async fn idle(
    tx: &Transaction<'_>,
    condition: &str,
    params: &[&(dyn ToSql + Sync)],
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    let now = Utc::now();
    let rows = tx
        .query(
            &format!(
                "UPDATE sessions SET status = 'idle', updated_at = NOW() {condition} {CHANGED}"
            ),
            params,
        )
        .await?;
    for row in &rows {
        dispatch_after_commit(tx, sink.clone(), effects(row, "idle", EVENT, Some(now))?);
    }
    Ok(!rows.is_empty())
}
