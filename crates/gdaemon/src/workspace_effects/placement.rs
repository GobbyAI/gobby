//! Workspace placement at the shared spawn occupancy boundary.

use std::future::Future;
use std::time::Duration;

use gobby_agents::spawn_occupancy::{SpawnClaim, SpawnOccupancy, SpawnResource};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{self, State, Terminal};
use gobby_terminals::{Uncertain, workspace_placement as storage};
use uuid::Uuid;

use storage::PlacementAttempt;

// Match the native inventory reconciler budget for the same fenced host operation.
const KILL_DEADLINE: Duration = Duration::from_secs(5);

fn claims(attempt: PlacementAttempt) -> [SpawnClaim; 2] {
    [
        SpawnClaim {
            resource: SpawnResource::WorkspacePane(attempt.pane_id),
            attempt_id: attempt.attempt_id,
        },
        SpawnClaim {
            resource: SpawnResource::Terminal(attempt.terminal_id),
            attempt_id: attempt.attempt_id,
        },
    ]
}

/// Mark newly reserved IDs before exposing either row. The supplied callback
/// writes the pane and layout through `tx`. Host dispatch follows COMMIT.
/// A cancelled waiter or an unobserved commit cannot release either claim.
async fn reserve(
    pool: &Pool,
    locks: &Registry,
    owner: &SpawnOccupancy,
    attempt: PlacementAttempt,
    terminal: &Terminal,
    reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _settlement = locks.lock(attempt.terminal_id).await;
    let [pane, terminal_claim] = claims(attempt);
    owner.mark(pane)?;
    if let Err(error) = owner.mark(terminal_claim) {
        owner.settle(pane)?;
        return Err(error.into());
    }
    let result = pool
        .transaction(None, async |tx| {
            reserve_pane(tx).await?;
            storage::insert_pending(tx, attempt, terminal).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
    if let Err(error) = &result
        && !matches!(
            error.downcast_ref::<TransactionError>(),
            Some(TransactionError::IndeterminateCommit(_))
        )
        && matches!(
            pool.read_snapshot(async |tx| storage::reservation_absent(tx, attempt).await)
                .await,
            Ok(true)
        )
    {
        owner.settle(pane)?;
        owner.settle(terminal_claim)?;
    }
    result
}

/// The startup owner supplies the completed predecessor fence and durable/host
/// reconciliation, including any recovered claims owned by other spawn paths.
/// Install a single complete snapshot, with the workspace rows read afterward.
async fn restore(
    pool: &Pool,
    machine: Uuid,
    owner: &SpawnOccupancy,
    fenced_reconciliation: impl Future<Output = anyhow::Result<Vec<SpawnClaim>>>,
) -> anyhow::Result<()> {
    let mut recovered = fenced_reconciliation.await?;
    let durable = pool
        .read_snapshot(async |tx| storage::unsettled(tx, machine).await)
        .await?;
    recovered.extend(durable.into_iter().flat_map(claims));
    owner.initialize(&recovered)?;
    Ok(())
}

async fn release_settled(
    pool: &Pool,
    locks: &Registry,
    owner: &SpawnOccupancy,
    attempt: PlacementAttempt,
) -> anyhow::Result<bool> {
    let _settlement = locks.lock(attempt.terminal_id).await;
    if !pool
        .read_snapshot(async |tx| storage::is_settled(tx, attempt).await)
        .await?
    {
        return Ok(false);
    }
    let [pane, terminal] = claims(attempt);
    let pane_released = owner.settle(pane)?;
    let terminal_released = owner.settle(terminal)?;
    Ok(pane_released || terminal_released)
}

#[derive(Debug, Eq, PartialEq)]
enum KillOutcome {
    Killed,
    Retained,
}

/// Execute compensation only for a pane-owned resource whose captured native
/// attempt and locator still match. Re-read occupancy at the host boundary.
async fn kill_after_guard(
    pool: &Pool,
    locks: &Registry,
    owner: &SpawnOccupancy,
    captured: &Terminal,
    owns_terminal: bool,
    kill: impl AsyncFnOnce(&Terminal) -> Result<(), Uncertain>,
) -> anyhow::Result<KillOutcome> {
    if !owns_terminal {
        return Ok(KillOutcome::Retained);
    }
    let _settlement = locks.lock(captured.id).await;
    pool.transaction(None, async |tx| {
        let Some(current) = repository::get_for_update(tx, captured.id).await? else {
            return Ok(KillOutcome::Retained);
        };
        if !matches!(current.state, State::Live | State::Orphaned)
            || current.state != captured.state
            || current.machine_id != captured.machine_id
            || current.project_id != captured.project_id
            || current.attempt_generation != captured.attempt_generation
            || current.attempt_started_at != captured.attempt_started_at
            || current.spawn_key != captured.spawn_key
            || current.host_epoch != captured.host_epoch
            || current.locator != captured.locator
            || current.locator_key != captured.locator_key
        {
            return Ok(KillOutcome::Retained);
        }
        let proven_dead = if owner
            .terminal_spawns_in_doubt(&[current.id])
            .is_ok_and(|held| held.is_empty())
        {
            matches!(
                tokio::time::timeout(KILL_DEADLINE, kill(&current)).await,
                Ok(Ok(()))
            )
        } else {
            false
        };
        storage::record_kill(tx, &current, proven_dead).await?;
        Ok(if proven_dead {
            KillOutcome::Killed
        } else {
            KillOutcome::Retained
        })
    })
    .await
}

async fn bind_owned(
    _pool: &Pool,
    _locks: &Registry,
    _owner: &SpawnOccupancy,
    _attempt: PlacementAttempt,
    _captured: &Terminal,
) -> anyhow::Result<bool> {
    Ok(false)
}

async fn rollback_owned(
    _pool: &Pool,
    _locks: &Registry,
    _owner: &SpawnOccupancy,
    _attempt: PlacementAttempt,
    _captured: &Terminal,
) -> anyhow::Result<Option<storage::PlacementRemoval>> {
    Ok(None)
}

#[cfg(test)]
#[path = "placement/tests.rs"]
mod tests;
