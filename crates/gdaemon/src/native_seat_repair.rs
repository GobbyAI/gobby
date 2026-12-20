//! Automatic native seat repair for Codex terminal sessions.
//!
//! A Codex TUI resumed in place has no argv thread key, so its hooks cannot name their
//! pane. Before such a hook runs, this owner rechecks the saved seat, or binds the one
//! native pane whose shell runs the session's CLI in the foreground. Every proof comes
//! from the kernel; the hook supplies nothing. Refusals change nothing and are not
//! errors: the hook proceeds unbound, as in Python.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::AutomaticTerminalRepair;
use gobby_terminals::native_seat::SeatProbe;
use uuid::Uuid;

/// How a repair reached its binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairPath {
    /// The saved seat was verified with no scan, lock or write.
    Fast,
    /// The one proven candidate was bound under the session and terminal locks.
    Scanned,
}

/// Why a repair left the session unbound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Unimplemented,
    /// Not a local terminal session in an owner status.
    Precondition,
    /// The recorded CLI does not own its terminal's foreground.
    NotOwned,
    /// The foreground process is not the session's CLI.
    CliMismatch,
    /// No single native pane proves the seat.
    NoUniqueCandidate,
    /// The session row changed before the lock.
    SessionChanged,
    /// The terminal row changed before the lock.
    TerminalChanged,
    /// The fresh OS proof under the locks differs from the scan's.
    PostLockProof,
    /// The pane's holder is live and its recorded process runs.
    LiveHolder,
    /// The pane's holder process could not be probed.
    HolderUnverifiable,
    /// Another live session claims the same CLI process.
    Competitor,
    /// A competing session's CLI identity cannot be read.
    CompetitorUnverifiable,
}

/// The result of one repair attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOutcome {
    Bound {
        terminal: Uuid,
        path: RepairPath,
        /// The stale holder the bind replaced, if any.
        previous: Option<Uuid>,
    },
    Refused(Refusal),
}

#[cfg(test)]
pub(crate) type BeforeLock = Box<dyn Fn() -> BoxFut<'static, ()> + Send + Sync>;

/// The terminal domain's automatic seat repair, bound to the sessions owner.
pub struct NativeSeatRepair {
    pool: Arc<Pool>,
    machine: Uuid,
    status: StatusSink,
    probe: Arc<dyn SeatProbe>,
    #[cfg(test)]
    before_lock: Option<BeforeLock>,
}

impl NativeSeatRepair {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        status: StatusSink,
        probe: Arc<dyn SeatProbe>,
    ) -> Self {
        Self {
            pool,
            machine,
            status,
            probe,
            #[cfg(test)]
            before_lock: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_before_lock(mut self, hook: BeforeLock) -> Self {
        self.before_lock = Some(hook);
        self
    }

    /// Verify or repair the session's native seat.
    pub(crate) async fn outcome(
        &self,
        _session: &SessionRow,
    ) -> Result<RepairOutcome, DomainError> {
        let _ = (&self.pool, self.machine, &self.status, &self.probe);
        #[cfg(test)]
        let _ = &self.before_lock;
        Ok(RepairOutcome::Refused(Refusal::Unimplemented))
    }
}

impl AutomaticTerminalRepair for NativeSeatRepair {
    fn repair<'a>(&'a self, session: &'a SessionRow) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async move { self.outcome(session).await.map(|_| ()) })
    }
}

#[cfg(test)]
mod tests;
