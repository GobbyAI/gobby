use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use serde_json::json;

use crate::jobs::storage_error;

pub(crate) const SCHEDULER_UNAVAILABLE: &str = "cron_scheduler_unavailable";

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
    error.class() == DomainErrorClass::Conflict
        && error
            .detail()
            .is_some_and(|detail| detail["code"] == "stale_epoch")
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
    capture(pool)?
        .scope(Box::pin(pool.fenced_transaction(None, work)))
        .await
}
