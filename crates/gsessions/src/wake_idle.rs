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
    observed_updated_at: DateTime<Utc>,
    horizon_ms: i64,
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    idle(
        tx,
        "AND last_activity IS NOT NULL
           AND FLOOR(EXTRACT(EPOCH FROM updated_at) * 1000)::bigint <= $4
           AND FLOOR(EXTRACT(EPOCH FROM last_activity) * 1000)::bigint <= $4",
        session,
        observed_updated_at,
        Some(horizon_ms),
        sink,
    )
    .await
}

/// Idles an active session whose turn has settled, if its last update is still
/// `observed_updated_at`. Returns whether the row changed; a change sends one status effect
/// after the commit.
pub async fn idle_prompt(
    tx: &Transaction<'_>,
    session: Uuid,
    observed_updated_at: DateTime<Utc>,
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    idle(tx, "", session, observed_updated_at, None, sink).await
}

/// Idles the row only while it is active and its last update is still `observed`, plus
/// `extra`, which reads the horizon as `$4`. last_activity is left alone.
async fn idle(
    tx: &Transaction<'_>,
    extra: &str,
    session: Uuid,
    observed: DateTime<Utc>,
    horizon_ms: Option<i64>,
    sink: &StatusSink,
) -> Result<bool, TransactionError> {
    let now = Utc::now();
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&now, &session, &observed];
    if let Some(horizon_ms) = &horizon_ms {
        params.push(horizon_ms);
    }
    let rows = tx
        .query(
            &format!(
                "UPDATE sessions SET status = 'idle', updated_at = $1
                 WHERE id = $2 AND status = 'active' AND updated_at = $3 {extra} {CHANGED}"
            ),
            &params,
        )
        .await?;
    for row in &rows {
        dispatch_after_commit(tx, sink.clone(), effects(row, "idle", EVENT, Some(now))?);
    }
    Ok(!rows.is_empty())
}
