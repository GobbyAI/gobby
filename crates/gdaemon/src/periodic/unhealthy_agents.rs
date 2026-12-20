//! The agent monitor's native unhealthy-run sweep (#26965), in the place of the worker's
//! `unhealthy-agents` step (`lifecycle_monitor.py:399`).
//!
//! One monitor pass is Python's `check_unhealthy_agents` (`agent_health.py`): the local sweep
//! ([`gobby_agents::unhealthy`]), then the remote run reconcile, which Python runs at the end
//! of the same pass in its own try. The reconcile stays Python's: the step asks for it through
//! one worker op, [`RECONCILE_OP`], after each pass that read its runs (condition A1).
//!
//! - A pass that cannot read its runs fails the step with a fixed text, so the rest of the
//!   monitor pass is skipped, as Python's raised sweep skips it. No op is called.
//! - A failed or unanswered op is logged by its code only. The pass's own result stands.
//! - With no worker ops the pass still runs, and the missing op is logged.
//! - A run whose check failed is logged with its run id and the kind of failure only.
//!
//! The step binds only where the agents family runs Native and its cut is active. No log line
//! carries a pid, an argument, the environment, a payload or a worker message.

use std::future::Future;
use std::io;
use std::sync::Arc;

use gobby_agents::runs::RunReadError;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::unhealthy::{SweepPass, UnhealthyPorts};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::{SpawnOwners, Uncertain};
use uuid::Uuid;

use super::natives::NativeContext;
use super::{NativeOutcome, NativeStep};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::workspace_effects::owners::CoexistingOwners;

/// The loop-list step the sweep replaces.
pub(crate) const STEP: &str = "unhealthy-agents";

/// The cut the loop list gives the step. The sessions steps share it.
pub(crate) const CUT: &str = "CP-WAVE2-CUT";

/// The worker op that runs the remote run reconcile once. It takes no params and answers
/// `{"available": false}`, or `{"available": true, "cleaned": n}`.
pub(crate) const RECONCILE_OP: &str = "agents.reconcile_remote_runs";

/// The step's error when its pass could not read the machine's runs. The read's own error can
/// quote a row, so it stays out of the outcome and the log.
pub(crate) const PASS_FAILED: &str = "the unhealthy-run sweep could not read its runs";

/// What the daemon gives the sweep beside its pool: the ports over its host terminal and the
/// session-end completion, and the sink for the session status changes an ending makes. The
/// daemon inserts one as a family extension.
pub(crate) struct SweepHost {
    pub(crate) ports: Arc<dyn UnhealthyPorts>,
    pub(crate) sessions: StatusSink,
}

/// Accepts only [`CUT`]. The sessions steps are active under the same id, so the agents
/// family's Native backend stays the sweep's only switch.
///
/// RED 5139: still refuses; GREEN 5140 lifts it.
pub(crate) fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// Builds the step from the lease's context: its write fence, the serve pool that fence
/// arms, the [`SweepHost`] extension and the machine id under the daemon's home. The worker
/// ops extension is optional. Refuses when any other input is missing.
///
/// RED 5139: still refuses; GREEN 5140 builds it.
pub(crate) fn step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Err(io::Error::other(
        "the native unhealthy-run sweep has no host terminal or session-end port yet",
    ))
}

/// The terminals one pass holds (sec-23402-5140-held-H): those of `terminals`, the pass's
/// own active runs' terminals from its run read, whose spawn `owners` says is in doubt.
/// `owners` is the coexisting owner set, the worker's answer joined with the native spawn
/// occupancy, as the session-end decision asks it. It is asked once per pass and never cached.
///
/// With no owners, or an answer that is uncertain or names a terminal outside `terminals`,
/// every terminal in `terminals` is held, never part of them, and one fixed-text line is
/// logged with no id and no error text.
///
/// RED 5139: stub; GREEN 5140 implements it.
pub(crate) async fn held_terminals<S: SpawnOwners>(
    _owners: Option<&S>,
    _terminals: &[Uuid],
) -> Vec<Uuid> {
    unimplemented!("GREEN 5140")
}

/// The owner set the sweep asks: the worker's answer alone while the daemon has no native
/// spawn occupancy, since no native spawn exists then; the worker's answer joined with that
/// occupancy when it has one. Without worker ops there is none, so every terminal is held.
pub(crate) enum SweepOwners<P> {
    Worker(P),
    Coexisting(CoexistingOwners<P>),
}

impl<P: SpawnOwners> SpawnOwners for SweepOwners<P> {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        match self {
            Self::Worker(python) => python.workspace_spawns_in_flight(ids).await,
            Self::Coexisting(owners) => owners.workspace_spawns_in_flight(ids).await,
        }
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        match self {
            Self::Worker(python) => python.terminal_spawns_in_doubt(ids).await,
            Self::Coexisting(owners) => owners.terminal_spawns_in_doubt(ids).await,
        }
    }
}

/// Builds the [`SweepOwners`] from the worker ops and the native spawn occupancy the family
/// context carries, either of which may be absent.
///
/// RED 5139a: stub keeping the RED 5139 rule (both, or none); GREEN 5140 falls back to the
/// worker alone when the occupancy is absent.
pub(crate) fn sweep_owners<P>(
    python: Option<P>,
    native: Option<Arc<SpawnOccupancy>>,
) -> Option<SweepOwners<P>> {
    python
        .zip(native)
        .map(|(python, native)| SweepOwners::Coexisting(CoexistingOwners { python, native }))
}

/// One monitor pass: `pass`, then [`RECONCILE_OP`] through `ops` when the pass read its runs.
/// The outcome counts the runs the pass ended and the remote runs the reconcile cleaned.
pub(crate) async fn monitor_pass<C>(
    _pass: impl Future<Output = Result<SweepPass, RunReadError>>,
    _ops: Option<&WorkerOps<C>>,
) -> NativeOutcome
where
    C: WorkerChannel + Send + 'static,
{
    unimplemented!("GREEN 5140")
}

#[cfg(test)]
#[path = "unhealthy_agents/tests.rs"]
pub(crate) mod tests;
