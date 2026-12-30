//! Dormant placed launch: an admitted launch run inside the workspace placement lifecycle.
//!
//! The lifecycle owns the pane. This composition supplies the dispatch budget, records
//! the launch outcome, and reports the attempt compensation and launch error.

use std::time::Duration;

use gobby_agents::spawn_execute::{self as decide, placement_wait, settle_placed_launch};
use gobby_core::postgres_pool::Transaction;
use gobby_terminals::Uncertain;
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::workspace_placement::PlacementAttempt;

use super::composition::LaunchOutcome;
use crate::workspace_effects::placement::{PlacementLifecycle, SpawnPlacement};

/// What a placed launch settled.
pub(crate) struct PlacedLaunch {
    pub(crate) placement: SpawnPlacement,
    /// Undo this attempt's own pending row and placement.
    pub(crate) compensate_attempt: bool,
    /// The bind's placement refusal. No daemon source supplies one yet.
    pub(crate) placement_error: Option<String>,
    /// The worker's own error for a failed launch, unchanged.
    pub(crate) error: Option<String>,
}

/// Run `launch` inside the placement lifecycle with the spawn's capped wait.
pub(crate) async fn placed_launch(
    base: PlacementLifecycle<'_>,
    spawn_timeout: Option<Duration>,
    attempt: PlacementAttempt,
    terminal: &Terminal,
    reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
    launch: impl AsyncFnOnce(&Terminal) -> LaunchOutcome,
) -> anyhow::Result<PlacedLaunch> {
    let mut lifecycle = base;
    lifecycle.spawn_budget = placement_wait(spawn_timeout);
    let pool = lifecycle.pool;
    // Set only when the launch answered inside the budget.
    let mut settled: Option<(decide::LaunchOutcome, Option<String>)> = None;
    let placement = lifecycle
        .spawn(attempt, terminal, reserve_pane, async |pending| {
            let (outcome, error) = match launch(pending).await {
                LaunchOutcome::HubReply(reply) if reply.success => {
                    (decide::LaunchOutcome::Launched, None)
                }
                LaunchOutcome::HubReply(reply) => (decide::LaunchOutcome::Failed, reply.error),
                LaunchOutcome::NotDispatched => (decide::LaunchOutcome::NotDispatched, None),
                LaunchOutcome::NodeRefused(error) => {
                    (decide::LaunchOutcome::NotDispatched, Some(error))
                }
                LaunchOutcome::NodeAccepted(_) | LaunchOutcome::InDoubt => {
                    (decide::LaunchOutcome::InDoubt, None)
                }
            };
            let exit = matches!(
                outcome,
                decide::LaunchOutcome::Failed | decide::LaunchOutcome::NotDispatched
            );
            settled = Some((outcome, error));
            pool.transaction(None, async |tx| {
                if exit {
                    exit_attempt(tx, pending).await?;
                }
                repository::get(tx, pending.id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("durable terminal attempt missing"))
            })
            .await
            .map_err(|_| Uncertain)
        })
        .await?;
    let Some((outcome, error)) = settled else {
        return Ok(PlacedLaunch {
            placement,
            compensate_attempt: false,
            placement_error: None,
            error: None,
        });
    };
    let settlement = settle_placed_launch(&decide::PlacedLaunch {
        outcome,
        bound_terminal: None,
        bind_error: None,
    });
    Ok(PlacedLaunch {
        // Only a fenced exit the lifecycle rolled back undoes the attempt.
        compensate_attempt: settlement.compensate_attempt
            && matches!(placement, SpawnPlacement::RolledBack(_)),
        placement_error: settlement.placement_error.map(str::to_owned),
        placement,
        error,
    })
}

/// Mark this attempt's own pending row exited. A row another attempt took over is left alone.
async fn exit_attempt(tx: &Transaction<'_>, pending: &Terminal) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE terminals SET state='exited', updated_at=now()
         WHERE id=$1::text::uuid AND state='pending' AND attempt_generation=$2
           AND attempt_started_at=$3::text::timestamptz",
        &[
            &pending.id.to_string(),
            &pending.attempt_generation,
            &pending.attempt_started_at.to_rfc3339(),
        ],
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
