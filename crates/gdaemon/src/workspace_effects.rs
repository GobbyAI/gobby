//! Python's two spawn owner sets, asked through the worker for the workspace guards and
//! the dead-pane sweep (ruling S9).

use std::future::Future;

use gobby_terminals::{OWNER_PROBE_BOUND, SpawnOwners, Uncertain};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

/// Asks one owner set within the per-call bound. Every op error, and every reply that
/// is not a list of the asked ids, is uncertain.
async fn ask<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    op: &str,
    params: Value,
    asked: &[Uuid],
) -> Result<Vec<Uuid>, Uncertain> {
    let reply = ops
        .invoke(op, params, Instant::now() + OWNER_PROBE_BOUND)
        .await
        .map_err(|_| Uncertain)?;
    let held: Vec<Uuid> = serde_json::from_value(reply).map_err(|_| Uncertain)?;
    if held.iter().all(|id| asked.contains(id)) {
        Ok(held)
    } else {
        Err(Uncertain)
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> SpawnOwners for WorkerOps<C> {
    fn workspace_spawns_in_flight(
        &self,
        pane_ids: &[Uuid],
    ) -> impl Future<Output = Result<Vec<Uuid>, Uncertain>> + Send {
        ask(
            self,
            "workspace_spawns_in_flight",
            json!({ "pane_ids": pane_ids }),
            pane_ids,
        )
    }

    fn terminal_spawns_in_doubt(
        &self,
        terminal_ids: &[Uuid],
    ) -> impl Future<Output = Result<Vec<Uuid>, Uncertain>> + Send {
        ask(
            self,
            "terminal_spawns_in_doubt",
            json!({ "terminal_ids": terminal_ids }),
            terminal_ids,
        )
    }
}

#[cfg(test)]
#[path = "workspace_effects/tests.rs"]
mod tests;
