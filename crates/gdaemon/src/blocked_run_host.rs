//! The daemon's side of an ending that a run's own refusals caused: what
//! [`gobby_agents::blocked_run::BlockedRunEnding`] asks before it stops the agent
//! (`src/gobby/workflows/engine/enforcement_checks.py:285-318`).
//!
//! Dormant. Nothing binds it until the native terminal host owns this machine's terminals.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_agents::blocked_run::{BlockedRunFacts, BlockedRunHost};
use gobby_agents::effects::EffectFailure;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::SpawnOwners;
use uuid::Uuid;

use crate::run_terminal::RunTerminals;

/// Reads what the ending of one of this machine's runs needs.
pub struct DaemonBlockedRuns<S> {
    _spawns: S,
}

impl<S: SpawnOwners + Send> DaemonBlockedRuns<S> {
    /// `spawns` answers which terminals an unfinished spawn still holds.
    pub fn new(
        _pool: Arc<Pool>,
        _hub: Uuid,
        _home: PathBuf,
        _terminals: Arc<RunTerminals>,
        spawns: S,
    ) -> Self {
        Self { _spawns: spawns }
    }
}

impl<S: SpawnOwners + Send> BlockedRunHost for DaemonBlockedRuns<S> {
    fn facts(&self, _run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>> {
        Box::pin(async {
            Err(EffectFailure {
                code: "facts_unavailable".to_owned(),
                stage: None,
            })
        })
    }
}

#[cfg(test)]
#[path = "blocked_run_host/tests.rs"]
mod tests;
