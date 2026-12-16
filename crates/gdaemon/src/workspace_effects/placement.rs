//! Workspace placement at the shared spawn occupancy boundary.

use std::future::Future;

use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::{Uncertain, workspace_placement as storage};
use uuid::Uuid;

use storage::PlacementAttempt;

async fn reserve(
    pool: &Pool,
    _owner: &SpawnOccupancy,
    attempt: PlacementAttempt,
    terminal: &Terminal,
    reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    pool.transaction(None, async |tx| {
        reserve_pane(tx).await?;
        storage::insert_pending(tx, attempt, terminal).await?;
        Ok(())
    })
    .await
}

async fn restore(
    _pool: &Pool,
    _machine: Uuid,
    owner: &SpawnOccupancy,
    fenced_reconciliation: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    fenced_reconciliation.await?;
    owner.initialize(&[])?;
    Ok(())
}

async fn release_settled(
    _pool: &Pool,
    _owner: &SpawnOccupancy,
    _attempt: PlacementAttempt,
) -> anyhow::Result<bool> {
    Ok(false)
}

#[derive(Debug, Eq, PartialEq)]
enum KillOutcome {
    Killed,
    Retained,
}

async fn kill_after_guard(
    _pool: &Pool,
    locks: &Registry,
    _owner: &SpawnOccupancy,
    terminal: &Terminal,
    _owns_terminal: bool,
    kill: impl Future<Output = Result<(), Uncertain>>,
) -> anyhow::Result<KillOutcome> {
    let _settlement = locks.lock(terminal.id).await;
    Ok(match kill.await {
        Ok(()) => KillOutcome::Killed,
        Err(_) => KillOutcome::Retained,
    })
}

#[cfg(test)]
#[path = "placement/tests.rs"]
mod tests;
