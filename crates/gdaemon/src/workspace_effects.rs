//! Python's two spawn owner sets, asked through the worker for the workspace guards and
//! the dead-pane sweep (ruling S9).

use std::future::Future;

use gobby_terminals::{OWNER_PROBE_BOUND, SpawnOwners, Uncertain};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

pub(crate) mod composition;
pub(crate) mod owners;
#[cfg(unix)]
pub(crate) mod pane_refs;
mod read_service;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until workspace placement activation")
)]
pub(crate) mod placement;
pub(crate) use placement::restore as restore_occupancy;

/// Asks one owner set within the per-call bound. Every op error, and every reply that
/// is not a list of the asked ids, is uncertain.
async fn ask<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    op: &str,
    params: Value,
    asked: &[Uuid],
) -> Result<Vec<Uuid>, Uncertain> {
    let reply = ops
        .invoke_read_only(op, params, Instant::now() + OWNER_PROBE_BOUND)
        .await
        .map_err(|error| match error {
            OpError::NotServing
            | OpError::UnknownCommand
            | OpError::OpFailed(_)
            | OpError::Deadline
            | OpError::Unwritten
            | OpError::Channel
            | OpError::Inadmissible => Uncertain,
        })?;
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

#[cfg(unix)]
impl<C: WorkerChannel + Send + Sync + 'static> gobby_terminals::workspace_pane_io::PaneCapture
    for crate::state_services::terminal_effects::TerminalToolEffects<C>
{
    async fn capture(
        &self,
        terminal: Uuid,
        lines: i64,
    ) -> Result<
        gobby_terminals::workspace_pane_io::PaneSnapshot,
        gobby_terminals::workspace_pane_io::PaneCaptureError,
    > {
        use gobby_terminals::workspace_pane_io::{PaneCaptureError, PaneSnapshot};

        let capture = self
            .capture_terminal(terminal, lines)
            .await
            .map_err(|error| match error {
                OpError::OpFailed(detail) => PaneCaptureError::Failed(detail),
                _ => PaneCaptureError::Unavailable,
            })?
            .ok_or(PaneCaptureError::Unavailable)?;
        Ok(PaneSnapshot {
            text: capture.text,
            truncated: capture.truncated,
            dropped_bytes: capture.dropped_bytes,
            total_bytes: capture.total_bytes,
        })
    }
}
