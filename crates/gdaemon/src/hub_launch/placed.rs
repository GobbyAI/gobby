//! Dormant placed launch: an admitted launch run inside the workspace placement lifecycle.
//!
//! The lifecycle owns the pane. This composition supplies the dispatch budget, records
//! the launch outcome, and reports the attempt compensation and launch error.

use std::time::Duration;

use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::Terminal;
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
    _base: PlacementLifecycle<'_>,
    _spawn_timeout: Option<Duration>,
    _attempt: PlacementAttempt,
    _terminal: &Terminal,
    _reserve_pane: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<()>,
    _launch: impl AsyncFnOnce(&Terminal) -> LaunchOutcome,
) -> anyhow::Result<PlacedLaunch> {
    Ok(PlacedLaunch {
        placement: SpawnPlacement::Refused,
        compensate_attempt: false,
        placement_error: Some("unsettled".to_owned()),
        error: Some("unsettled".to_owned()),
    })
}

#[cfg(test)]
mod tests;
