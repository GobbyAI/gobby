//! The native `terminal-run-sessions` step (src/gobby/worker/periodic/agents.py:102): close the
//! terminals ended runs left behind, release the claimed tasks of ended runs whose agent is
//! proven gone, and expire the live sessions of ended runs.
//!
//! Dormant. No host binds a production [`crate::capture::RunTerminal`] yet, so the daemon
//! never binds the step.

use std::fmt::Display;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{Pool, RowError};
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::WriteError;
use serde_json::Value;
use tokio_postgres::Row;
use tokio_postgres::types::FromSql;
use uuid::Uuid;

use crate::runs::RunStatus;
use crate::termination_execution::parked;

mod close;
mod expire;
mod host;
pub mod presence;
mod recover;

pub use presence::{GroupState, RecoveryPair, RecoveryPorts};

/// The time one pass may spend on presence questions and stops together, in production.
pub const HOST_BUDGET: Duration = Duration::from_secs(15);

/// The run statuses that end a run.
const ENDED: &[&str] = &["success", "error", "timeout", "cancelled"];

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

impl PassOutcome {
    /// Keep the first error.
    fn fail(&mut self, error: impl Display) {
        if self.error.is_none() {
            self.error = Some(error.to_string());
        }
    }
}

/// The step's state across passes: where close and recover stopped when the host budget ran
/// out. Neither wraps around within a pass; reaching the end starts the next pass from the
/// beginning.
#[derive(Debug, Default)]
pub struct RunRecovery {
    /// The last (run, terminal) close asked about.
    close_cursor: Option<(Uuid, Uuid)>,
    /// The last run recover decided.
    recover_cursor: Option<Uuid>,
}

impl RunRecovery {
    /// Runs close, recover and expire once. A failing part leaves the others to run.
    pub async fn pass(&mut self, pass: &Pass<'_>) -> PassOutcome {
        let host = host::Host {
            pass,
            deadline: Instant::now() + pass.host_budget,
        };
        // Read once, so every run of the pass is judged against the same boot moment.
        let uptime = pass.ports.uptime();
        let mut outcome = PassOutcome::default();
        self.close_cursor = close::close(&host, self.close_cursor, &mut outcome).await;
        self.recover_cursor =
            recover::recover(&host, self.recover_cursor, uptime, &mut outcome).await;
        expire::expire(pass, &mut outcome).await;
        outcome
    }
}

/// Whether a run with this stored ending is ended and not parked by a daemon stop.
fn settled(status: &str, reason: Option<&str>, metadata: Option<Value>) -> bool {
    RunStatus::parse(status)
        .is_some_and(|status| ENDED.contains(&status.as_str()) && !parked(status, reason, metadata))
}

/// Read one column; a decode failure is the pool's row-mapping error.
fn col<'a, T: FromSql<'a>>(row: &'a Row, idx: usize) -> Result<T, WriteError> {
    row.try_get(idx)
        .map_err(|error| WriteError::Transaction(RowError::from(error).into()))
}

/// The run status, terminal reason and resume metadata at columns `first..first + 3` of `row`,
/// settled.
fn settled_row(row: &Row, first: usize) -> Result<bool, WriteError> {
    let status: String = col(row, first)?;
    let reason: Option<String> = col(row, first + 1)?;
    let metadata: Option<Value> = col(row, first + 2)?;
    Ok(settled(&status, reason.as_deref(), metadata))
}
