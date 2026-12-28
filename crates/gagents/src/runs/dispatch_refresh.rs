//! Renews the dispatch leases of this machine's active runs
//! (`src/gobby/agents/lifecycle_reconciliation.py:283`).

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use uuid::Uuid;

use super::RunReadError;
use super::restart::{Lease, metadata, renew_dispatch_lease};

/// The runs one pass reads (`DISPATCH_MUTEX_REFRESH_BATCH_SIZE`, `lifecycle_reconciliation.py:33`).
const PAGE: i64 = 100;

/// What one pass did.
#[derive(Debug, PartialEq, Eq)]
pub struct DispatchRefresh {
    /// Runs whose lease was renewed or restored.
    pub refreshed: u64,
    /// Runs without a task, no longer active, or without a lease of their own.
    pub skipped: u64,
    /// The offset of the next pass; zero once the list is through.
    pub next_offset: i64,
}

/// Renews one page of leases, each in its own transaction. An empty page past the start begins
/// again at the first. After an error the leases already renewed stay renewed.
pub async fn refresh_dispatch_leases(
    pool: &Pool,
    machine: Uuid,
    mut offset: i64,
) -> Result<DispatchRefresh, RunReadError> {
    let mut runs = active_runs(pool, machine, offset).await?;
    if runs.is_empty() && offset != 0 {
        offset = 0;
        runs = active_runs(pool, machine, offset).await?;
    }
    let (mut refreshed, mut skipped, mut read) = (0, 0, 0);
    for run in runs {
        if pool
            .fenced_transaction(None, async |tx| refresh_one(tx, machine, run).await)
            .await?
        {
            refreshed += 1;
        } else {
            skipped += 1;
        }
        read += 1;
    }
    Ok(DispatchRefresh {
        refreshed,
        skipped,
        next_offset: if read == PAGE { offset + read } else { 0 },
    })
}

async fn active_runs(
    pool: &Pool,
    machine: Uuid,
    offset: i64,
) -> Result<Vec<Uuid>, TransactionError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id FROM agent_runs
             WHERE machine_id = $1 AND status IN ('queued', 'pending', 'running')
             ORDER BY started_at ASC, id ASC LIMIT $2 OFFSET $3",
            &[&machine, &PAGE, &offset],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Locks the run before its lease, as the restart pass does, so a run that ended since the page
/// was read gets no lease.
async fn refresh_one(tx: &Transaction<'_>, machine: Uuid, run: Uuid) -> Result<bool, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT task_id, resume_metadata_json FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND status IN ('queued', 'pending', 'running')
             FOR UPDATE",
            &[&run, &machine],
        )
        .await?
    else {
        return Ok(false);
    };
    let Some(task) = row.get(0) else {
        return Ok(false);
    };
    let lease = renew_dispatch_lease(tx, task, run, &metadata(row.get(1))).await?;
    Ok(lease == Lease::Refreshed)
}
