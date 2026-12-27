//! Isolated observability retention and snapshot iterations.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::Value;

use crate::authority::admit;

pub const TOOL_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const TOOL_ARCHIVE_INTERVAL: Duration = Duration::from_secs(86_400);
pub const TOOL_STARTUP_WINDOW: Duration = Duration::from_secs(300);
pub const TOOL_CLEANUP_STARTUP_DELAY: Duration = Duration::from_secs(24);
pub const TOOL_ARCHIVE_STARTUP_DELAY: Duration = Duration::from_secs(165);
pub const SPAN_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const OBSERVATION_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const METRIC_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(60);

pub const TOOL_CLEANUP_RETENTION_DAYS: i32 = 7;
pub const TOOL_ARCHIVE_RETENTION_DAYS: i32 = 30;
pub const SPAN_RETENTION_DAYS: i32 = 7;
pub const OBSERVATION_RETENTION_DAYS: i32 = 30;
pub const METRIC_SNAPSHOT_RETENTION_HOURS: i32 = 24;
pub const METRIC_SNAPSHOT_CLEANUP_BATCH: i64 = 1_000;

#[derive(Debug)]
pub enum IterationError {
    InvalidToolRetention,
    CutoffOutOfRange,
    /// Holds `TransactionError::Stale` when the daemon lease was lost; nothing was written.
    Database(TransactionError),
}

impl From<TransactionError> for IterationError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<tokio_postgres::Error> for IterationError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error.into())
    }
}

/// Saving and trimming run separately so each effect has its own result.
#[derive(Debug)]
pub struct SnapshotOutcome {
    pub save: Result<(), TransactionError>,
    pub trim: Result<u64, IterationError>,
}

pub async fn cleanup_tool_metrics(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<u64, IterationError> {
    cleanup_metrics(pool, now, retention_days, None).await
}

pub(crate) async fn cleanup_project_tool_metrics(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
    project: uuid::Uuid,
) -> Result<u64, IterationError> {
    cleanup_metrics(pool, now, retention_days, Some(project)).await
}

async fn cleanup_metrics(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
    project: Option<uuid::Uuid>,
) -> Result<u64, IterationError> {
    if retention_days < 1 {
        return Err(IterationError::InvalidToolRetention);
    }
    let cutoff = retention_cutoff(now, chrono::TimeDelta::days(i64::from(retention_days)))?;
    admit(pool)?;
    pool.fenced_transaction(None, async |tx| {
        let row = tx
            .query_one(
                "WITH archived AS (
                DELETE FROM tool_metrics WHERE last_called_at < $1
                  AND ($2::uuid IS NULL OR project_id = $2)
                RETURNING project_id, server_name, tool_name, last_called_at,
                          call_count, success_count, failure_count, total_latency_ms
             ), rollup AS (
                SELECT project_id, server_name, tool_name, date(last_called_at) AS metric_date,
                       SUM(call_count) AS total_calls, SUM(success_count) AS total_success,
                       SUM(failure_count) AS total_failure, SUM(total_latency_ms) AS total_latency
                FROM archived
                GROUP BY project_id, server_name, tool_name, date(last_called_at)
             ), upserted AS (
                INSERT INTO tool_metrics_daily (
                    project_id, server_name, tool_name, date, call_count, success_count,
                    failure_count, total_latency_ms, avg_latency_ms
                )
                SELECT project_id, server_name, tool_name, metric_date, total_calls,
                       total_success, total_failure, total_latency,
                       total_latency / NULLIF(total_calls, 0)
                FROM rollup
                ON CONFLICT (project_id, server_name, tool_name, date) DO UPDATE SET
                    call_count = tool_metrics_daily.call_count + excluded.call_count,
                    success_count = tool_metrics_daily.success_count + excluded.success_count,
                    failure_count = tool_metrics_daily.failure_count + excluded.failure_count,
                    total_latency_ms = tool_metrics_daily.total_latency_ms
                                     + excluded.total_latency_ms,
                    avg_latency_ms = (tool_metrics_daily.total_latency_ms
                                      + excluded.total_latency_ms)
                                   / (tool_metrics_daily.call_count + excluded.call_count)
                RETURNING 1
             )
             SELECT COUNT(*) FROM archived",
                &[&cutoff, &project],
            )
            .await?;
        Ok(row.try_get::<_, i64>(0)? as u64)
    })
    .await
}

pub async fn archive_tool_events(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<u64, IterationError> {
    let cutoff = retention_cutoff(now, chrono::TimeDelta::days(i64::from(retention_days)))?;
    admit(pool)?;
    pool.fenced_transaction(None, async |tx| {
        let row = tx
            .query_one(
                "WITH archived AS (
                DELETE FROM metrics_events WHERE created_at < $1
                RETURNING event_type, project_id, server_name, name, success, latency_ms, result
             ), rollup AS (
                SELECT event_type, project_id, COALESCE(server_name, '') AS server_name, name,
                       COUNT(*) AS call_count,
                       COUNT(*) FILTER (WHERE success IS TRUE) AS success_count,
                       COUNT(*) FILTER (WHERE success IS FALSE) AS failure_count,
                       COALESCE(SUM(latency_ms), 0) AS total_latency_ms,
                       COUNT(*) FILTER (WHERE result = 'block') AS block_count,
                       COUNT(*) FILTER (WHERE result = 'allow') AS allow_count
                FROM archived
                GROUP BY event_type, project_id, COALESCE(server_name, ''), name
             ), upserted AS (
                INSERT INTO metrics_events_archive (
                    event_type, project_id, server_name, name, call_count, success_count,
                    failure_count, total_latency_ms, block_count, allow_count
                )
                SELECT event_type, project_id, server_name, name, call_count, success_count,
                       failure_count, total_latency_ms, block_count, allow_count
                FROM rollup
                ON CONFLICT (event_type, project_id, server_name, name) DO UPDATE SET
                    call_count = metrics_events_archive.call_count + excluded.call_count,
                    success_count = metrics_events_archive.success_count + excluded.success_count,
                    failure_count = metrics_events_archive.failure_count + excluded.failure_count,
                    total_latency_ms = metrics_events_archive.total_latency_ms
                                     + excluded.total_latency_ms,
                    block_count = metrics_events_archive.block_count + excluded.block_count,
                    allow_count = metrics_events_archive.allow_count + excluded.allow_count
                RETURNING 1
             )
             SELECT COUNT(*) FROM archived",
                &[&cutoff],
            )
            .await?;
        Ok(row.try_get::<_, i64>(0)? as u64)
    })
    .await
}

pub async fn cleanup_spans(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<u64, IterationError> {
    let cutoff = retention_cutoff(now, chrono::TimeDelta::days(i64::from(retention_days)))?;
    admit(pool)?;
    pool.fenced_transaction(None, async |tx| {
        Ok(tx
            .execute("DELETE FROM spans WHERE created_at < $1", &[&cutoff])
            .await?)
    })
    .await
}

pub async fn cleanup_observations(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<u64, IterationError> {
    // Last-seen timestamps are refreshed at most once per hour.
    let retention =
        chrono::TimeDelta::days(i64::from(retention_days.max(1))) + chrono::TimeDelta::hours(1);
    let cutoff = retention_cutoff(now, retention)?;
    admit(pool)?;
    pool.fenced_transaction(None, async |transaction| {
        let affected = transaction
            .query(
                "WITH expired AS (
                DELETE FROM unmodeled_observation_events WHERE last_seen_at < $1
                RETURNING source, kind, name, server_name, tool_type
             )
             SELECT source, kind, name, server_name, tool_type, COUNT(*)
             FROM expired
             GROUP BY source, kind, name, server_name, tool_type
             ORDER BY source, kind, name, server_name, tool_type",
                &[&cutoff],
            )
            .await?;
        let mut deleted_count = 0;
        for key in affected {
            let source: &str = key.try_get(0)?;
            let kind: &str = key.try_get(1)?;
            let name: &str = key.try_get(2)?;
            let server_name: &str = key.try_get(3)?;
            let tool_type: &str = key.try_get(4)?;
            deleted_count += key.try_get::<_, i64>(5)? as u64;
            transaction
                .execute(
                    "WITH remaining AS (
                    SELECT COUNT(*) AS count, MIN(first_seen_at) AS first_seen_at,
                           MAX(last_seen_at) AS last_seen_at,
                           (ARRAY_AGG(session_id
                               ORDER BY last_seen_at DESC, first_seen_at DESC))[1]
                               AS example_session_id,
                           (ARRAY_AGG(sample_keys
                               ORDER BY last_seen_at DESC, first_seen_at DESC))[1]
                               AS sample_keys,
                           (ARRAY_AGG(sample_hash
                               ORDER BY last_seen_at DESC, first_seen_at DESC))[1]
                               AS sample_hash
                    FROM unmodeled_observation_events
                    WHERE source = $1 AND kind = $2 AND name = $3
                      AND server_name = $4 AND tool_type = $5
                 ), refreshed AS (
                    UPDATE unmodeled_observations AS aggregate
                    SET count = remaining.count,
                        first_seen_at = remaining.first_seen_at,
                        last_seen_at = remaining.last_seen_at,
                        example_session_id = remaining.example_session_id,
                        sample_keys = remaining.sample_keys,
                        sample_hash = remaining.sample_hash
                    FROM remaining
                    WHERE source = $1 AND kind = $2 AND name = $3
                      AND server_name = $4 AND tool_type = $5 AND remaining.count > 0
                    RETURNING 1
                 )
                 DELETE FROM unmodeled_observations
                 WHERE source = $1 AND kind = $2 AND name = $3
                   AND server_name = $4 AND tool_type = $5 AND (SELECT count FROM remaining) = 0",
                    &[&source, &kind, &name, &server_name, &tool_type],
                )
                .await?;
        }
        Ok(deleted_count)
    })
    .await
}

/// Both effects run under one capture of the lease: the caller's, or else the one current at
/// the start. A trim never runs under an owner that took over after the save. Another pool's
/// capture refuses both.
pub async fn snapshot_metrics(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_hours: i32,
    payload: &Value,
) -> SnapshotOutcome {
    // `admit` refuses only as unfenced, so both effects can report it.
    let Ok(capture) = admit(pool) else {
        return SnapshotOutcome {
            save: Err(TransactionError::Unfenced),
            trim: Err(TransactionError::Unfenced.into()),
        };
    };
    capture
        .scope(async {
            SnapshotOutcome {
                save: save_snapshot(pool, now, payload).await,
                trim: trim_snapshots(pool, now, retention_hours).await,
            }
        })
        .await
}

/// Runs the worker-row snapshot sequence under one authority capture. A save error
/// ends the pass before retention, and a trim error leaves the saved snapshot committed.
pub async fn snapshot_periodic_metrics(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_hours: i32,
    payload: &Value,
) -> Result<u64, IterationError> {
    let capture = admit(pool)?;
    capture
        .scope(async {
            save_snapshot(pool, now, payload).await?;
            trim_snapshots(pool, now, retention_hours).await
        })
        .await
}

async fn save_snapshot(
    pool: &Pool,
    now: DateTime<Utc>,
    payload: &Value,
) -> Result<(), TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES ($1, $2)",
            &[&now, &payload],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn trim_snapshots(
    pool: &Pool,
    now: DateTime<Utc>,
    retention_hours: i32,
) -> Result<u64, IterationError> {
    let cutoff = retention_cutoff(now, chrono::TimeDelta::hours(i64::from(retention_hours)))?;
    pool.fenced_transaction(None, async |tx| {
        Ok(tx
            .execute(
                "DELETE FROM metric_snapshots WHERE id IN (
                    SELECT id FROM metric_snapshots WHERE timestamp < $1
                    ORDER BY timestamp ASC LIMIT $2
                 )",
                &[&cutoff, &METRIC_SNAPSHOT_CLEANUP_BATCH],
            )
            .await?)
    })
    .await
}

fn retention_cutoff(
    now: DateTime<Utc>,
    retention: chrono::TimeDelta,
) -> Result<DateTime<Utc>, IterationError> {
    now.checked_sub_signed(retention)
        .ok_or(IterationError::CutoffOutOfRange)
}
