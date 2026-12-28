//! Hub-global token-event retention. Raw details expire; lifetime usage does not.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{DedicatedSession, Pool, TransactionError};
use tokio::sync::watch;

const OWNER_LOCK: &str = "hub-retention:token-events";
const BATCH_SIZE: u64 = 10_000;
const MAX_BATCHES: usize = 20;
const BATCH_YIELD: Duration = Duration::from_millis(100);
const DAY_SECONDS: u64 = 24 * 60 * 60;
const DAILY_RUN_SECONDS: u64 = 3 * 60 * 60 + 30 * 60;
const PRUNE_SQL: &str = include_str!("retention/prune.sql");
/// The cycle session's bounds, applied to each batch transaction too.
const BATCH_BOUNDS: &str = "SET LOCAL statement_timeout = '30s'; SET LOCAL lock_timeout = '2s'";

#[derive(Debug, Default, PartialEq, Eq)]
struct CycleReport {
    owner: bool,
    deleted: u64,
    batches: usize,
}

/// Startup jitter spreads connection attempts; the advisory lock elects the owner.
pub(crate) async fn run(pool: Arc<Pool>, machine_id: uuid::Uuid, mut stop: watch::Receiver<bool>) {
    let mut delay = Duration::from_secs((machine_id.as_u128() % 901) as u64);
    loop {
        if wait_or_stop(&mut stop, delay).await {
            return;
        }
        match run_cycle(&pool, &mut stop).await {
            Ok(report) => tracing::info!(
                target: "gobby.retention",
                "gdaemon token_events retention owner={} deleted={} batches={}",
                report.owner,
                report.deleted,
                report.batches
            ),
            Err(error) => tracing::warn!(
                target: "gobby.retention",
                "gdaemon token_events retention failed: {error:#}"
            ),
        }
        delay = until_daily_run(SystemTime::now());
    }
}

async fn run_cycle(pool: &Pool, stop: &mut watch::Receiver<bool>) -> Result<CycleReport> {
    let session = pool.dedicated_session().await?;
    session
        .simple_query("SET statement_timeout = '30s'; SET lock_timeout = '2s'")
        .await?;
    let rows = session
        .query(
            "SELECT (clock_timestamp() - INTERVAL '180 days')::text",
            &[],
        )
        .await?;
    let cutoff: String = rows[0].try_get(0)?;
    cycle_at(pool, &session, &cutoff, stop).await
}

/// One cycle: `session` holds the owner lock, and each batch is its own guarded transaction
/// on `pool`, so a batch commits only under the lifetime's write fence.
async fn cycle_at(
    pool: &Pool,
    session: &DedicatedSession,
    cutoff: &str,
    stop: &mut watch::Receiver<bool>,
) -> Result<CycleReport> {
    if stopping(stop) || !session.try_session_lock(OWNER_LOCK).await? {
        return Ok(CycleReport::default());
    }
    // DedicatedSession discards its connection on drop, releasing the cycle lock
    // on success, error, or cancellation without lending it to another borrower.
    let mut report = CycleReport {
        owner: true,
        ..CycleReport::default()
    };
    for index in 0..MAX_BATCHES {
        if stopping(stop) {
            break;
        }
        let deleted = prune_batch(pool, cutoff).await?;
        if deleted == 0 {
            break;
        }
        report.deleted += deleted;
        report.batches += 1;
        tracing::info!(
            target: "gobby.retention",
            "gdaemon token_events retention batch={} deleted={deleted}",
            report.batches
        );
        if deleted < BATCH_SIZE || index + 1 == MAX_BATCHES {
            break;
        }
        // Shutdown is checked between transactions, never by cancelling a batch.
        if wait_or_stop(stop, BATCH_YIELD).await {
            break;
        }
    }
    Ok(report)
}

/// Archives and deletes one batch of expired events. Usage is archived per (session, message
/// key), with unkeyed events under the `''` key, so the audit can tell which expired events
/// are already counted.
async fn prune_batch(pool: &Pool, cutoff: &str) -> Result<u64> {
    let count: i64 = pool
        .transaction_with_local(Some(BATCH_BOUNDS), None, async |txn| {
            let rows = txn.query(PRUNE_SQL, &[&cutoff]).await?;
            Ok::<_, TransactionError>(rows[0].try_get(0)?)
        })
        .await
        .context("archive and delete expired token-event batch")?;
    u64::try_from(count).context("invalid token-event deletion count")
}

fn stopping(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow() || stop.has_changed().is_err()
}

async fn wait_or_stop(stop: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if stopping(stop) {
        return true;
    }
    tokio::select! {
        _ = stop.changed() => true,
        () = tokio::time::sleep(delay) => false,
    }
}

fn until_daily_run(now: SystemTime) -> Duration {
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let today = seconds / DAY_SECONDS * DAY_SECONDS + DAILY_RUN_SECONDS;
    let next = if today > seconds {
        today
    } else {
        today + DAY_SECONDS
    };
    Duration::from_secs(next - seconds)
}

#[cfg(test)]
#[path = "retention/tests.rs"]
mod tests;
