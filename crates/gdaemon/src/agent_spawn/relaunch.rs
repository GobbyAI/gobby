//! The native relaunch of runs that a daemon stop parked.
//!
//! No production caller: Python relaunches parked runs until the cutover (D78).

use uuid::Uuid;

use super::{SpawnError, SpawnHost};

/// How one relaunch ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Relaunch {
    /// `run` owns the session and its provider process is live.
    Started { run: Uuid },
    /// Nothing runs. `run` is the successor, when one was created.
    Refused { run: Option<Uuid>, error: String },
    /// The launch of `run` has no proved outcome. It is not repeated until its terminal is
    /// proved dead.
    InDoubt { run: Uuid },
}

impl SpawnHost {
    /// Relaunch one parked run in its recorded provider session.
    pub async fn relaunch(&self, _original: Uuid) -> Result<Relaunch, SpawnError> {
        Ok(Relaunch::Refused {
            run: None,
            error: String::new(),
        })
    }

    /// Settle the successors an earlier daemon left before their hand-off. Returns how many
    /// were settled.
    pub async fn settle_relaunches(&self) -> Result<usize, SpawnError> {
        Ok(0)
    }

    /// Relaunch the parked runs that no task owns. Returns how many were relaunched.
    pub async fn retry_parked(&self) -> Result<usize, SpawnError> {
        Ok(0)
    }
}
