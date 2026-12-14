//! Ends a run on its third identical refusal.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::RunTermination;
use uuid::Uuid;

use crate::capture::RunTerminal;
use crate::effects::EffectFailure;
use crate::runs::completion::CompletionDelivery;
use crate::termination::SandboxViolations;

/// What only the daemon side knows about a run that is about to end.
pub struct BlockedRunFacts {
    /// `None` when the run has no terminal.
    pub terminal: Option<Arc<dyn RunTerminal>>,
    /// Tool calls, then turns.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: Vec<Uuid>,
}

/// The daemon side of an ending.
pub trait BlockedRunHost: Send + Sync {
    /// Looks up what the ending of `run_id` needs.
    fn facts(&self, run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>>;
}

/// Ends runs that their own refusals blocked.
pub struct BlockedRunEnding;

impl BlockedRunEnding {
    #[must_use]
    pub fn new(
        _pool: Arc<Pool>,
        _host: Arc<dyn BlockedRunHost>,
        _delivery: Arc<dyn CompletionDelivery>,
        _sessions: StatusSink,
    ) -> Self {
        Self
    }
}

impl RunTermination for BlockedRunEnding {
    /// Not built yet: no run is ended.
    fn fail<'a>(
        &'a self,
        _run_id: &'a str,
        _error: &'a str,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}
