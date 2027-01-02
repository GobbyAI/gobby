//! Python's two spawn owner sets, asked before any row lock (ruling S9).
//!
//! A guard reads the affected pane rows unlocked, asks the owner sets about them,
//! then locks the rows and re-validates them by state. An owner that cannot answer
//! within the bound, or names an id it was not asked about, is uncertain, and an
//! uncertain owner never reads as owning nothing.

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use super::model::{Error, ExpectedPanes};

/// The bound on each owner call (`docs/port/map-v2.md:982`).
pub const OWNER_PROBE_BOUND: Duration = Duration::from_secs(2);

/// An owner set gave no usable answer.
#[derive(Debug)]
pub struct Uncertain;

/// Python's spawn owner sets: the workspace spawns in flight and the terminal
/// spawns in doubt. Each answers the subset of the asked ids it holds.
pub trait SpawnOwners: Sync {
    fn workspace_spawns_in_flight(
        &self,
        pane_ids: &[Uuid],
    ) -> impl Future<Output = Result<Vec<Uuid>, Uncertain>> + Send;

    fn terminal_spawns_in_doubt(
        &self,
        terminal_ids: &[Uuid],
    ) -> impl Future<Output = Result<Vec<Uuid>, Uncertain>> + Send;
}

/// The pane rows a guarded mutation touches.
#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Workspace(Uuid),
    Tab(Uuid),
    Panes(&'a [Uuid]),
}

impl Scope<'_> {
    fn filter(self) -> (&'static str, Vec<Uuid>) {
        match self {
            Self::Workspace(id) => ("t.workspace_id = ANY($1)", vec![id]),
            Self::Tab(id) => ("p.tab_id = ANY($1)", vec![id]),
            Self::Panes(ids) => ("p.id = ANY($1)", ids.to_vec()),
        }
    }
}

async fn panes(tx: &Transaction<'_>, scope: Scope<'_>, lock: bool) -> Result<ExpectedPanes, Error> {
    let (filter, ids) = scope.filter();
    let lock = if lock { " FOR UPDATE OF p" } else { "" };
    let sql = format!(
        "SELECT p.id, p.terminal_id FROM workspace_panes p
         JOIN workspace_tabs t ON t.id = p.tab_id WHERE {filter} ORDER BY p.id{lock}"
    );
    let rows = tx.query(&sql, &[&ids]).await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// Reads the scope's panes and their terminals without holding a row lock.
pub(super) async fn read_panes(pool: &Pool, scope: Scope<'_>) -> Result<ExpectedPanes, Error> {
    pool.transaction(None, async |tx| panes(tx, scope, false).await)
        .await
}

pub(super) fn changed() -> Error {
    // workspaces.py:982
    Error::Busy("Panes changed since they were read; retry".into())
}

/// Locks the scope's pane rows and refuses busy when they differ from `expected`.
pub(super) async fn recheck(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    expected: Option<&ExpectedPanes>,
) -> Result<(), Error> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if &panes(tx, scope, true).await? != expected {
        return Err(changed());
    }
    Ok(())
}

pub(super) async fn subset(
    call: impl Future<Output = Result<Vec<Uuid>, Uncertain>>,
    asked: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, Uncertain> {
    let held: BTreeSet<Uuid> = tokio::time::timeout(OWNER_PROBE_BOUND, call)
        .await
        .map_err(|_| Uncertain)??
        .into_iter()
        .collect();
    if held.is_subset(asked) {
        Ok(held)
    } else {
        Err(Uncertain)
    }
}

/// Asks the pane set, then the terminal set, and refuses busy when either holds
/// one of `expected`'s panes or cannot answer. An empty set is not asked.
pub(super) async fn refuse_owned(
    owners: &impl SpawnOwners,
    expected: &ExpectedPanes,
) -> Result<(), Error> {
    // Native: Python reads its sets in process and has no uncertain answer.
    let uncertain = |_| Error::Busy("Spawn ownership could not be confirmed; retry".into());
    let panes: BTreeSet<Uuid> = expected.keys().copied().collect();
    let terminals: BTreeSet<Uuid> = expected.values().flatten().copied().collect();
    let mut pending = BTreeSet::new();
    if !panes.is_empty() {
        pending = in_flight(owners, &panes).await.map_err(uncertain)?;
    }
    let mut in_doubt = BTreeSet::new();
    if !terminals.is_empty() {
        let ids: Vec<Uuid> = terminals.iter().copied().collect();
        in_doubt = subset(owners.terminal_spawns_in_doubt(&ids), &terminals)
            .await
            .map_err(uncertain)?;
    }
    for (pane, terminal) in expected {
        if pending.contains(pane) || terminal.is_some_and(|id| in_doubt.contains(&id)) {
            // workspaces.py:984–987
            return Err(Error::Busy(
                format!("Pane {pane} has a spawn in flight; retry").into(),
            ));
        }
    }
    Ok(())
}

/// Asks the pane set which of `panes` has a spawn in flight.
pub(super) async fn in_flight(
    owners: &impl SpawnOwners,
    panes: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, Uncertain> {
    let ids: Vec<Uuid> = panes.iter().copied().collect();
    subset(owners.workspace_spawns_in_flight(&ids), panes).await
}

/// The workspace's panes whose terminal is absent or settled, read without a lock
/// (workspaces.py:919–925).
pub(super) async fn dead_candidates(
    pool: &Pool,
    workspace: Uuid,
) -> Result<Vec<(Uuid, Option<Uuid>)>, Error> {
    pool.transaction_with_local(Some(super::STATEMENT_LIMIT), None, async |tx| {
        let rows = tx
            .query(
                "SELECT p.id, p.terminal_id FROM workspace_panes p
                 JOIN workspace_tabs t ON t.id = p.tab_id
                 LEFT JOIN terminals term ON term.id = p.terminal_id
                 WHERE t.workspace_id = $1
                   AND (term.state IS NULL OR term.state NOT IN ('pending', 'live', 'orphaned'))
                 ORDER BY p.id",
                &[&workspace],
            )
            .await?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    })
    .await
}
