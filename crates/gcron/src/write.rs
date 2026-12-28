use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use serde_json::json;
use tokio::time::Instant;

use crate::jobs::storage_error;

pub(crate) const SCHEDULER_UNAVAILABLE: &str = "cron_scheduler_unavailable";
pub(crate) const WRITE_TIMEOUT: &str = "cron_write_timeout";
const COMMIT_UNKNOWN: &str = "cron_commit_unknown";
/// How long one write may take before its COMMIT, all lock waits together. A write holds the
/// lease's fence key, so a takeover waits as long; one takeover attempt waits 5 s.
const WRITE_LIMIT: Duration = Duration::from_secs(2);

pub(crate) enum WriteError {
    Domain(DomainError),
    Contended,
}

impl From<DomainError> for WriteError {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl From<TransactionError> for WriteError {
    fn from(error: TransactionError) -> Self {
        Self::Domain(storage_error(error))
    }
}

pub(crate) fn stale() -> DomainError {
    DomainError::new(DomainErrorClass::Conflict, "Cron write authority is stale")
        .with_detail(json!({"code": "stale_epoch"}))
}

pub(crate) fn is_stale(error: &DomainError) -> bool {
    has_code(error, DomainErrorClass::Conflict, "stale_epoch")
}

pub(crate) fn timed_out() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Cron storage did not answer in time",
    )
    .with_detail(json!({"code": WRITE_TIMEOUT}))
}

/// Whether a write gave up at its limit. It changed nothing.
pub fn is_write_timeout(error: &DomainError) -> bool {
    has_code(error, DomainErrorClass::Unavailable, WRITE_TIMEOUT)
}

pub(crate) fn commit_unknown() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Cron storage did not confirm the write",
    )
    .with_detail(json!({"code": COMMIT_UNKNOWN}))
}

/// Whether a write lost its connection at COMMIT, so it may or may not have been stored.
pub fn is_commit_unknown(error: &DomainError) -> bool {
    has_code(error, DomainErrorClass::Unavailable, COMMIT_UNKNOWN)
}

fn has_code(error: &DomainError, class: DomainErrorClass, code: &str) -> bool {
    error.class() == class && error.detail().is_some_and(|detail| detail["code"] == code)
}

/// Preserve the admitted epoch across awaits. A capture from another pool
/// must never fall back to this pool's current authority.
pub(crate) fn capture(pool: &Pool) -> Result<FenceCapture, DomainError> {
    let bound = pool.capture_fence();
    let capture = FenceCapture::current().unwrap_or_else(|| bound.clone());
    if !capture.same_authority(&bound) {
        capture.note_refused();
        return Err(stale());
    }
    Ok(capture)
}

pub(crate) async fn write<T>(
    pool: &Pool,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, DomainError>,
) -> Result<T, DomainError> {
    match transaction(pool, async |tx| work(tx).await.map_err(WriteError::Domain)).await {
        Ok(value) => Ok(value),
        Err(WriteError::Domain(error)) => Err(error),
        Err(WriteError::Contended) => Err(DomainError::new(
            DomainErrorClass::Conflict,
            "Cron job already active",
        )),
    }
}

pub(crate) async fn transaction<T>(
    pool: &Pool,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, WriteError>,
) -> Result<T, WriteError> {
    // On the heap: held inline, the transaction grows every scheduler step above it until a
    // default thread stack overflows.
    let deadline = Instant::now() + WRITE_LIMIT;
    capture(pool)?
        .scope(Box::pin(
            pool.fenced_transaction_bounded(deadline, None, work),
        ))
        .await
}
