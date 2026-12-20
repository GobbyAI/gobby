//! The native `terminal-run-sessions` step (src/gobby/worker/periodic/agents.py:102): close the
//! terminals ended runs left behind, release the claimed tasks of ended runs whose agent is
//! proven gone, and expire the live sessions of ended runs.
//!
//! Dormant. No host binds a production [`crate::capture::RunTerminal`] yet, so the daemon
//! never binds the step.

use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

pub mod presence;

pub use presence::{GroupState, RecoveryPair, RecoveryPorts};

/// The time one pass may spend on presence questions and stops together, in production.
pub const HOST_BUDGET: Duration = Duration::from_secs(15);

/// What one pass works with.
#[derive(Clone)]
pub struct Pass<'a> {
    pub pool: &'a Pool,
    pub sessions: StatusSink,
    pub machine_id: Uuid,
    pub ports: &'a dyn RecoveryPorts,
    /// Terminals whose spawn is still in doubt.
    pub held_terminals: &'a [Uuid],
    /// The time this pass may spend on presence questions and stops together.
    pub host_budget: Duration,
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassOutcome {
    /// The terminals marked exited.
    pub closed: Vec<Uuid>,
    /// The released claims, as (run, task).
    pub released: Vec<(Uuid, Uuid)>,
    /// The sessions expired.
    pub expired: u64,
    /// The first error of the three parts.
    pub error: Option<String>,
}

/// The step's state across passes.
#[derive(Debug, Default)]
pub struct RunRecovery(());

impl RunRecovery {
    /// Runs close, recover and expire once.
    pub async fn pass(&mut self, _pass: &Pass<'_>) -> PassOutcome {
        PassOutcome::default()
    }
}
