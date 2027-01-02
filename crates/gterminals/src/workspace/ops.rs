//! The workspace mutations Python runs with `refuse_in_flight=True`, and the
//! dead-pane sweep, each asking the spawn owner sets before any row lock.

use std::collections::BTreeSet;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::layout::Axis;
use super::model::{Error, ExpectedPanes, LayoutChange, Tab, Workspace};
use super::occupancy::{self, Scope, SpawnOwners};
use super::repository;

/// Reads the scope's panes and refuses busy when an owner holds one of them.
async fn probed(
    pool: &Pool,
    owners: &impl SpawnOwners,
    scope: Scope<'_>,
) -> Result<ExpectedPanes, Error> {
    let expected = occupancy::read_panes(pool, scope).await?;
    occupancy::refuse_owned(owners, &expected).await?;
    Ok(expected)
}

/// The closes take the panes whose terminals their caller checked, and delete no others.
pub(crate) async fn close_workspace(
    pool: &Pool,
    owners: &impl SpawnOwners,
    workspace: Uuid,
    expected: &ExpectedPanes,
) -> Result<Workspace, Error> {
    occupancy::refuse_owned(owners, expected).await?;
    repository::close(pool, workspace, Some(expected)).await
}

pub(crate) async fn move_tab(
    pool: &Pool,
    owners: &impl SpawnOwners,
    tab: Uuid,
    target: Uuid,
    position: i64,
) -> Result<LayoutChange, Error> {
    let expected = probed(pool, owners, Scope::Tab(tab)).await?;
    repository::move_tab(pool, tab, target, position, Some(&expected)).await
}

pub(crate) async fn close_tab(
    pool: &Pool,
    owners: &impl SpawnOwners,
    tab: Uuid,
    expected: &ExpectedPanes,
) -> Result<LayoutChange, Error> {
    occupancy::refuse_owned(owners, expected).await?;
    repository::close_tab(pool, tab, Some(expected)).await
}

pub(crate) async fn remove_pane(
    pool: &Pool,
    owners: &impl SpawnOwners,
    pane: Uuid,
    expected: &ExpectedPanes,
) -> Result<LayoutChange, Error> {
    occupancy::refuse_owned(owners, expected).await?;
    repository::remove_pane(pool, pane, Some(expected)).await
}

pub(crate) async fn swap(
    pool: &Pool,
    owners: &impl SpawnOwners,
    first: Uuid,
    second: Uuid,
) -> Result<Tab, Error> {
    let expected = probed(pool, owners, Scope::Panes(&[first, second])).await?;
    repository::swap_panes(pool, first, second, Some(&expected)).await
}

pub(crate) async fn move_pane(
    pool: &Pool,
    owners: &impl SpawnOwners,
    pane: Uuid,
    target: Uuid,
    beside: Option<Uuid>,
    axis: Axis,
) -> Result<LayoutChange, Error> {
    // Python refuses this before its transaction, so before any guard.
    repository::refuse_beside_itself(pane, beside)?;
    let expected = probed(pool, owners, Scope::Panes(&[pane])).await?;
    repository::move_pane(pool, pane, target, beside, axis, Some(&expected)).await
}

pub(crate) async fn rebalance(
    pool: &Pool,
    owners: &impl SpawnOwners,
    tab: Uuid,
    columns: i64,
    rows: Option<i64>,
    arrangement: &str,
) -> Result<Tab, Error> {
    let expected = probed(pool, owners, Scope::Tab(tab)).await?;
    repository::rebalance(pool, tab, columns, rows, arrangement, Some(&expected)).await
}

/// Prunes the workspace's dead panes (workspaces.py:900–955). An unbound candidate
/// is dead only when the pane set answers that its spawn is not in flight; on an
/// uncertain answer every unbound candidate stays and the dead bound ones still go.
pub(crate) async fn sweep_dead_panes(
    pool: &Pool,
    owners: &impl SpawnOwners,
    workspace: Uuid,
) -> Result<LayoutChange, Error> {
    let candidates = occupancy::dead_candidates(pool, workspace).await?;
    let unbound: BTreeSet<Uuid> = candidates
        .iter()
        .filter(|(_, terminal)| terminal.is_none())
        .map(|(pane, _)| *pane)
        .collect();
    let in_flight = if unbound.is_empty() {
        BTreeSet::new()
    } else {
        occupancy::in_flight(owners, &unbound)
            .await
            .unwrap_or_else(|_| unbound.clone())
    };
    let dead: Vec<Uuid> = candidates
        .into_iter()
        .map(|(pane, _)| pane)
        .filter(|pane| !in_flight.contains(pane))
        .collect();
    repository::sweep(pool, workspace, &dead).await
}
