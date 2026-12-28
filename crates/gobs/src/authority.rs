//! Which capture of the daemon lease an observability write runs under.

use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};

/// The caller's capture of `pool`, kept even when stale or revoked so the transaction reports
/// it; with no capture in force, the pool's current one. A capture of another pool is refused:
/// the transaction itself would ignore it and run under `pool`'s current lease.
pub(crate) fn admit(pool: &Pool) -> Result<FenceCapture, TransactionError> {
    match FenceCapture::current_for(pool) {
        Some(capture) => Ok(capture),
        None if FenceCapture::current().is_some() => Err(TransactionError::Unfenced),
        None => Ok(pool.capture_fence()),
    }
}
