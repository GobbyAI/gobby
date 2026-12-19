//! The runner every code-index hub job shares, and the projection sync breaker.
//! Dormant: no periodic step registers a job until the family is activated.

pub mod breaker;
pub mod child;
pub mod maintenance;
pub mod maintenance_sweep;
mod run;
pub mod sync;
pub mod sync_hub;
pub mod trigger;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

pub use run::{
    Interrupted, JobCtx, JobError, JobGuard, JobOutcome, JobSlot, JobSpec, run_async, run_blocking,
};

/// The project a per-project job works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: String,
    pub root: PathBuf,
}
