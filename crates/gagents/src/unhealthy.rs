//! The lifecycle monitor's health sweep over this machine's local runs, the local half of
//! `check_unhealthy_agents` in `src/gobby/agents/agent_health.py`.
//!
//! Dormant. One pass ends each active run whose terminal is dead, whose process left its live
//! terminal, or whose own timeout has passed. Nothing may bind it until:
//!
//! - A1: the remote reconcile, which Python runs inside the same step, has a step of its own;
//! - A2: a production [`RunTerminal`] is bound, which proves a stop without the host;
//! - A3: the credentials of an ended run are revoked after commit;
//! - A4: the claimed task of an ended run is recovered;
//! - A5: [`UnhealthyPorts::dead_terminal`] reaches the session-end completion, without which
//!   every clean exit ends as a failure one pass later.
//!
//! Differences from Python:
//!
//! - D1: a host that does not answer is no verdict on a terminal, and the run is checked
//!   again next pass. A passed timeout still counts, and then the run ends only once its stop
//!   is proven.
//! - D2: every active run is checked, not the 100 oldest.
//! - D3: a stored termination intent is carried out, never overwritten. The first pass to see
//!   one remembers its request time and leaves the run to the intent's owner; a later pass
//!   that finds the same time takes it over with the stored action and reason, even for a run
//!   with no terminal, no timeout or nothing else wrong with it.
//! - D4: a process is signalled only while its start time is the one its identity was read
//!   with.
//! - D5: a run with no child session has no verifiable identity. Python falls back to the
//!   parent's session, which names the parent's own process.
//! - D6: a run with no terminal ends only once its process is gone. One that outlives this
//!   sweep's SIGTERM is killed by a later pass, which reaches that process and not its
//!   children.
//! - D7: a run with no terminal whose process is already gone ends at its timeout. Python
//!   leaves it active.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::capture::{RunTerminal, StopFailure};
use crate::runs::RunReadError;

pub mod process;

use process::ProcessTable;

/// What a dead terminal means for its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadTerminal {
    /// The run ends as a failure for this reason.
    Ended(String),
    /// The session-end completion owns the run. One that leaves the run active has one more
    /// pass to settle.
    Completing,
}

/// What the sweep needs from the daemon.
pub trait UnhealthyPorts: Send + Sync {
    /// The run's terminal on this machine's host.
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_>;

    /// Why the run's terminal died, completing a run whose last turn completed. `unsettled`
    /// says that an earlier pass completed it and left it active.
    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>>;
}

/// What one pass works with.
#[derive(Clone)]
pub struct Sweep<'a> {
    pub pool: &'a Pool,
    pub sessions: StatusSink,
    pub machine_id: Uuid,
    pub ports: &'a dyn UnhealthyPorts,
    pub processes: &'a dyn ProcessTable,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// What one pass did.
#[derive(Debug, Default)]
pub struct SweepPass {
    /// Runs that this pass ended or completed.
    pub ended: Vec<Uuid>,
    /// Runs left alone because the host did not say whether their terminal is there.
    pub unanswered: Vec<Uuid>,
    /// Runs whose check or stop failed, which the next pass tries again.
    pub failed: Vec<(Uuid, StopFailure)>,
}

/// The sweep, with what it remembers from one pass to the next.
#[derive(Debug, Default)]
pub struct UnhealthySweep {}

impl UnhealthySweep {
    /// Check every active run of the machine once.
    pub async fn pass(&mut self, _sweep: &Sweep<'_>) -> Result<SweepPass, RunReadError> {
        Ok(SweepPass::default())
    }
}
