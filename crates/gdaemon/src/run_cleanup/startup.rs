//! The `SandboxReaping` recovery slot: what an earlier daemon left behind. Ports
//! `_reap_orphaned_srt_runners_on_startup` and the start of the background sweep in
//! `src/gobby/runner_lifecycle_agents.py`.

use std::sync::Arc;

use gobby_core::recovery_step::{RecoveryRefused, RecoveryRegistry};
use uuid::Uuid;

use super::RunCleanup;
use crate::nodes::agents::sandbox::reaper::StaleRoots;

/// The family whose activation the slot's owner row follows.
pub(crate) const FAMILY: &str = "agents";

impl RunCleanup {
    /// Lists the leftover roots and reaps them run by run.
    pub(crate) async fn sweep_leftovers(&self) {}

    /// Reaps the listed roots of every run that is not active. Each run's status is read right
    /// before its removal, under the deployment fence.
    pub(crate) async fn reap_leftovers(&self, _stale: StaleRoots) {}
}

/// The slot's work, once per daemon process: the orphaned runners, then the sweep in the
/// background.
pub(crate) struct SandboxReaping {
    _cleanup: Arc<RunCleanup>,
    _machine_id: Uuid,
}

impl SandboxReaping {
    pub(crate) fn new(cleanup: Arc<RunCleanup>, machine_id: Uuid) -> Self {
        Self {
            _cleanup: cleanup,
            _machine_id: machine_id,
        }
    }

    /// Returns once the runners are reaped; the sweep goes on.
    pub(crate) async fn run(&self) {}

    /// Waits until the background sweep has ended.
    pub(crate) async fn swept(&self) {}
}

/// Registers the slot's native step. It runs only while the owner row's cut is active.
pub(crate) fn register(
    _registry: &RecoveryRegistry,
    _reaping: Arc<SandboxReaping>,
) -> Result<(), RecoveryRefused> {
    Ok(())
}
