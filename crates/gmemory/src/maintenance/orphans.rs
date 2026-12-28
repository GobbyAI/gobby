//! The fenced steps of a reconcile pass. Each fails with [`TransactionError`] once the pass no
//! longer holds the write fence it started with, and that error ends the pass.
//!
//! The stores hold no fence of their own, so a lease lost between a step here and the store write
//! after it can still cost that one batch.

use std::{collections::HashSet, time::Duration};

use gobby_core::{
    postgres_pool::{DedicatedSession, Pool, TransactionError},
    write_fence::StaleAuthority,
};
use tokio::time::Instant;
use uuid::Uuid;

/// Bounds the checkout and the fence wait of one step.
const BUDGET: Duration = Duration::from_secs(5);

/// Check the write fence before a write that has no transaction of its own.
pub(super) async fn ensure_authority(pool: &Pool) -> Result<(), TransactionError> {
    pool.fenced_transaction_until(Instant::now() + BUDGET, None, async |_| {
        Ok::<_, TransactionError>(())
    })
    .await?;
    ensure_not_revoked(pool)
}

pub(super) async fn ensure_authority_on(
    pool: &Pool,
    session: &mut DedicatedSession,
) -> Result<(), TransactionError> {
    pool.fenced_transaction_on_until(session, Instant::now() + BUDGET, async |_| {
        Ok::<_, TransactionError>(())
    })
    .await?;
    ensure_not_revoked(pool)
}

/// The pass keeps the binding it captured, so its transactions do not see the pool being revoked
/// while the hub still holds the same epoch.
fn ensure_not_revoked(pool: &Pool) -> Result<(), TransactionError> {
    if pool.capture_fence().is_armed_for(pool) {
        Ok(())
    } else {
        Err(StaleAuthority::revoked().into())
    }
}

/// The ids in `batch` that still belong to no live memory. A memory's row commits before its
/// projections are written, so an id listed in a store is found here if its memory is new.
pub(super) async fn confirm(
    pool: &Pool,
    batch: &[String],
) -> Result<Vec<String>, TransactionError> {
    let ids = uuids(batch);
    let live = pool
        .fenced_transaction_until(Instant::now() + BUDGET, None, async |tx| {
            let rows = tx
                .query(
                    "SELECT id FROM memories WHERE id = ANY($1) AND deleted_at IS NULL",
                    &[&ids],
                )
                .await?;
            Ok::<_, TransactionError>(
                rows.iter()
                    .map(|row| row.get::<_, Uuid>(0).to_string())
                    .collect::<HashSet<_>>(),
            )
        })
        .await?;
    ensure_not_revoked(pool)?;
    Ok(batch
        .iter()
        .filter(|id| !live.contains(*id))
        .cloned()
        .collect())
}

/// The memory ids in `batch`. A store can hold other ids, which no memory can own.
pub(super) fn uuids(batch: &[String]) -> Vec<Uuid> {
    batch.iter().filter_map(|id| id.parse().ok()).collect()
}
