//! Persistence for the Sessions stop signal and reads for coordination holds.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

const SELECT_SIGNAL: &str = "SELECT session_id, source, reason, requested_at, acknowledged_at
    FROM session_stop_signals WHERE session_id = $1::text::uuid";

#[derive(Debug, PartialEq, Eq)]
pub struct StopSignal {
    pub session_id: Uuid,
    pub source: String,
    pub reason: Option<String>,
    pub requested_at: DateTime<Utc>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

pub async fn signal_stop(
    pool: &Pool,
    session_id: &str,
    source: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> Result<StopSignal, DomainError> {
    pool.transaction(None, async |txn| -> Result<_, TransactionError> {
        let inserted = txn
            .query_opt(
                "INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
                 VALUES ($1::text::uuid, $2, $3, $4)
                 ON CONFLICT (session_id) DO UPDATE SET session_id = session_stop_signals.session_id
                 WHERE session_stop_signals.acknowledged_at IS NULL
                 RETURNING session_id, source, reason, requested_at, acknowledged_at",
                &[&session_id, &source, &reason, &now],
            )
            .await?;
        // The conflicting row remains locked until we have read its acknowledged signal.
        let row = match inserted {
            Some(row) => row,
            None => txn.query_one(SELECT_SIGNAL, &[&session_id]).await?,
        };
        Ok(stop_signal(&row)?)
    })
    .await
    .map_err(DomainError::internal)
}

pub async fn get_signal(pool: &Pool, session_id: &str) -> Result<Option<StopSignal>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    client
        .query_opt(SELECT_SIGNAL, &[&session_id])
        .await
        .and_then(|row| row.as_ref().map(stop_signal).transpose())
        .map_err(DomainError::internal)
}

const SELECT_SCOPED_SIGNAL: &str = "SELECT signal.session_id, signal.source, signal.reason,
            signal.requested_at, signal.acknowledged_at
     FROM session_stop_signals AS signal
     JOIN sessions AS session_row ON session_row.id = signal.session_id
     WHERE signal.session_id = $1::text::uuid AND session_row.project_id = $2";

/// Read a signal only if the session belongs to the project in the same snapshot.
pub async fn get_signal_scoped(
    pool: &Pool,
    session_id: &str,
    project_id: Uuid,
) -> Result<Option<StopSignal>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    client
        .query_opt(SELECT_SCOPED_SIGNAL, &[&session_id, &project_id])
        .await
        .and_then(|row| row.as_ref().map(stop_signal).transpose())
        .map_err(DomainError::internal)
}

/// Read a project-scoped signal inside the caller's transaction.
///
/// The session id is already a UUID, so the text cast cannot fail and abort the
/// caller's transaction.
pub async fn get_signal_scoped_in(
    txn: &Transaction<'_>,
    session_id: Uuid,
    project_id: Uuid,
) -> Result<Option<StopSignal>, TransactionError> {
    let row = txn
        .query_opt(
            SELECT_SCOPED_SIGNAL,
            &[&session_id.to_string(), &project_id],
        )
        .await?;
    Ok(row.as_ref().map(stop_signal).transpose()?)
}

/// Count the unresolved coordination waits that hold an admitted session's stop.
pub async fn count_active_waits(
    client: &Client,
    waiter_session_id: Uuid,
) -> Result<u64, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT COUNT(*) FROM coordination_waits AS wait
             JOIN sessions AS owner ON owner.id = wait.owner_session_id
             WHERE wait.waiter_session_id = $1 AND wait.outcome = 'waiting'
               AND wait.expires_at > clock_timestamp()
               AND owner.status NOT IN ('completed', 'cancelled', 'closed', 'expired', 'deleted')",
            &[&waiter_session_id],
        )
        .await?;
    let count: i64 = row.try_get(0)?;
    // PostgreSQL COUNT(*) returns a nonnegative bigint.
    Ok(count as u64)
}

pub async fn acknowledge(
    pool: &Pool,
    session_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "UPDATE session_stop_signals SET acknowledged_at = $2
             WHERE session_id = $1::text::uuid AND acknowledged_at IS NULL",
            &[&session_id, &now],
        )
        .await
    })
    .await
    .map(|count| count > 0)
    .map_err(DomainError::internal)
}

pub async fn clear(pool: &Pool, session_id: &str) -> Result<bool, DomainError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "DELETE FROM session_stop_signals WHERE session_id = $1::text::uuid",
            &[&session_id],
        )
        .await
    })
    .await
    .map(|count| count > 0)
    .map_err(DomainError::internal)
}

fn stop_signal(row: &Row) -> Result<StopSignal, tokio_postgres::Error> {
    Ok(StopSignal {
        session_id: row.try_get("session_id")?,
        source: row.try_get("source")?,
        reason: row.try_get("reason")?,
        requested_at: row.try_get("requested_at")?,
        acknowledged_at: row.try_get("acknowledged_at")?,
    })
}
