//! Workspace placement at the shared spawn occupancy boundary.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use anyhow::Context;
use gobby_agents::spawn_occupancy::{SpawnClaim, SpawnOccupancy, SpawnResource};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{self, Backend, State, Terminal};
use gobby_terminals::{Uncertain, workspace_placement as storage};
use uuid::Uuid;

use storage::PlacementAttempt;

// Match the native inventory reconciler budget for the same fenced host operation.
const KILL_DEADLINE: Duration = Duration::from_secs(5);

pub(crate) fn claims(attempt: PlacementAttempt) -> [SpawnClaim; 2] {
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
) -> anyhow::Result<Terminal> {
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
            repository::get(tx, attempt.terminal_id)
                .await?
                .context("committed placement requires a pending terminal")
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
pub(crate) async fn restore(
    pool: &Pool,
    machine: Uuid,
    owner: &SpawnOccupancy,
    fenced_reconciliation: impl Future<Output = anyhow::Result<Vec<SpawnClaim>>>,
) -> anyhow::Result<()> {
    let mut recovered = fenced_reconciliation.await?;
    // Startup scopes this single-statement read to its captured lease fence.
    let durable = pool
        .transaction(None, async |tx| storage::unsettled(tx, machine).await)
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
    settle_claims(owner, attempt)
}

fn settle_claims(owner: &SpawnOccupancy, attempt: PlacementAttempt) -> anyhow::Result<bool> {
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
            || current.backend != captured.backend
            || current.ownership != captured.ownership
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
        // A terminal can be adopted again after the close commits and publishes.
        if tx
            .query_opt(
                "SELECT 1 FROM workspace_panes WHERE terminal_id=$1",
                &[&current.id],
            )
            .await?
            .is_some()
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
    pool: &Pool,
    locks: &Registry,
    owner: &SpawnOccupancy,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> anyhow::Result<bool> {
    let _settlement = locks.lock(attempt.terminal_id).await;
    if !owner.holds_all(&claims(attempt))? {
        return Ok(false);
    }
    let bound = pool
        .transaction(None, async |tx| {
            storage::bind_owned(tx, attempt, captured).await
        })
        .await;
    let bound = match bound {
        Err(storage::PlacementError::PaneMoved) => false,
        other => other?,
    };
    if bound {
        settle_claims(owner, attempt)?;
    }
    Ok(bound)
}

async fn rollback_owned(
    pool: &Pool,
    locks: &Registry,
    owner: &SpawnOccupancy,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> anyhow::Result<Option<storage::PlacementRemoval>> {
    let _settlement = locks.lock(attempt.terminal_id).await;
    if !owner.holds_all(&claims(attempt))? {
        return Ok(None);
    }
    for retry in [true, false] {
        match pool
            .transaction(None, async |tx| {
                storage::rollback_owned(tx, attempt, captured).await
            })
            .await
        {
            Err(storage::PlacementError::PaneMoved) if retry => continue,
            Err(storage::PlacementError::PaneMoved) => return Ok(None),
            result => {
                let removal = result?;
                if removal.is_some() {
                    settle_claims(owner, attempt)?;
                }
                return Ok(removal);
            }
        }
    }
    Ok(None)
}

/// Machine and project scope come from the admitted workspace operation.
pub(crate) struct PlacementLifecycle<'a> {
    pub(crate) pool: &'a Pool,
    pub(crate) locks: &'a Registry,
    pub(crate) owner: &'a SpawnOccupancy,
    pub(crate) machine_id: Uuid,
    pub(crate) project_id: Uuid,
    // The admitted caller supplies its host dispatch budget.
    pub(crate) spawn_budget: Duration,
}

pub(crate) enum SpawnPlacement {
    Bound,
    RolledBack(storage::PlacementRemoval),
    Retained,
    Refused,
}

struct CloseTarget<'a> {
    terminal: &'a Terminal,
    owns_terminal: bool,
}

impl PlacementLifecycle<'_> {
    /// `commit_layout` must perform the guarded close and return its committed delta.
    async fn close(
        &self,
        targets: &[CloseTarget<'_>],
        commit_layout: impl AsyncFnOnce() -> anyhow::Result<storage::PlacementRemoval>,
        publish: impl AsyncFnOnce(&storage::PlacementRemoval) -> anyhow::Result<()>,
        mut kill: impl AsyncFnMut(&Terminal) -> Result<(), Uncertain>,
    ) -> anyhow::Result<storage::PlacementRemoval> {
        let owned = targets.iter().filter(|target| target.owns_terminal);
        anyhow::ensure!(
            owned.clone().all(|target| self.contains(target.terminal)),
            "close target is outside the admitted workspace scope"
        );
        let change = commit_layout().await?;
        publish(&change).await?;
        let removed_owned: HashSet<_> = change.change["removed_panes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pane| pane["owns_terminal"].as_bool() == Some(true))
            .filter_map(|pane| Uuid::parse_str(pane["terminal_id"].as_str()?).ok())
            .collect();
        for target in owned.filter(|target| removed_owned.contains(&target.terminal.id)) {
            kill_after_guard(
                self.pool,
                self.locks,
                self.owner,
                target.terminal,
                true,
                async |terminal| kill(terminal).await,
            )
            .await?;
        }
        Ok(change)
    }

    fn contains(&self, terminal: &Terminal) -> bool {
        terminal.machine_id == self.machine_id && terminal.project_id == self.project_id
    }

    async fn adopt(
        &self,
        pane_id: Uuid,
        terminal_id: Uuid,
        reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let _settlement = self.locks.lock(terminal_id).await;
        self.pool
            .transaction(None, async |tx| {
                let Some(terminal) = repository::get_for_update(tx, terminal_id).await? else {
                    return Ok(false);
                };
                if terminal.state != State::Live
                    || !self.contains(&terminal)
                    || !self
                        .owner
                        .terminal_spawns_in_doubt(&[terminal_id])?
                        .is_empty()
                {
                    return Ok(false);
                }
                if tx
                    .query_opt(
                        "SELECT 1 FROM workspace_panes WHERE terminal_id=$1",
                        &[&terminal_id],
                    )
                    .await?
                    .is_some()
                {
                    return Ok(false);
                }
                reserve_pane(tx).await?;
                let updated = tx.execute(
                "UPDATE workspace_panes p SET terminal_id=$1, owns_terminal=false, updated_at=now()
                 FROM workspace_tabs t JOIN workspaces w ON w.id=t.workspace_id
                 WHERE p.id=$2 AND p.tab_id=t.id AND p.terminal_id IS NULL
                   AND w.machine_id=$3 AND t.project_id=$4",
                &[&terminal_id, &pane_id, &self.machine_id, &self.project_id],
            ).await?;
                anyhow::ensure!(
                    updated == 1,
                    "adoption requires an unbound pane in the admitted scope"
                );
                Ok(true)
            })
            .await
    }

    pub(crate) async fn spawn(
        &self,
        attempt: PlacementAttempt,
        terminal: &Terminal,
        reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
        dispatch: impl AsyncFnOnce(&Terminal) -> Result<Terminal, Uncertain>,
    ) -> anyhow::Result<SpawnPlacement> {
        if !self.contains(terminal)
            || terminal.backend != Backend::Native
            || terminal.state != State::Pending
            || terminal.id != attempt.terminal_id
        {
            return Ok(SpawnPlacement::Refused);
        }
        let pending = reserve(
            self.pool,
            self.locks,
            self.owner,
            attempt,
            terminal,
            reserve_pane,
        )
        .await?;
        // Dispatch follows the reservation commit. Cancellation or a lost reply
        // leaves the attempt and both claims for durable reconciliation.
        let Ok(Ok(outcome)) = tokio::time::timeout(self.spawn_budget, dispatch(&pending)).await
        else {
            return Ok(SpawnPlacement::Retained);
        };
        if !self.contains(&outcome)
            || outcome.id != pending.id
            || outcome.backend != pending.backend
            || outcome.ownership != pending.ownership
            || outcome.spawn_key != pending.spawn_key
            || outcome.attempt_generation != pending.attempt_generation
            || outcome.attempt_started_at != pending.attempt_started_at
        {
            return Ok(SpawnPlacement::Retained);
        }
        match outcome.state {
            State::Live => {
                let bound =
                    bind_owned(self.pool, self.locks, self.owner, attempt, &outcome).await?;
                Ok(if bound {
                    SpawnPlacement::Bound
                } else {
                    SpawnPlacement::Retained
                })
            }
            State::Exited => Ok(rollback_owned(
                self.pool, self.locks, self.owner, attempt, &outcome,
            )
            .await?
            .map_or(SpawnPlacement::Retained, SpawnPlacement::RolledBack)),
            State::Pending | State::Orphaned => Ok(SpawnPlacement::Retained),
        }
    }
}

#[cfg(test)]
#[path = "placement/tests.rs"]
mod tests;
