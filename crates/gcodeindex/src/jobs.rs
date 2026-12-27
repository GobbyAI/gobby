//! The runner every code-index hub job shares, and the projection sync breaker.
//! Dormant: [`native`] registers the maintenance and sync steps, which bind only once the
//! family's Native backend activates their cut.

pub mod breaker;
pub mod child;
pub mod maintenance;
pub mod maintenance_launch;
pub mod maintenance_log;
pub mod maintenance_sweep;
pub mod native;
pub mod nightly;
pub mod prune;
mod run;
pub mod sync;
pub mod sync_hub;
pub mod trigger;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

pub use gobby_code::node::hub::{
    DEFAULT_LOCK_POLL, RepairOptions, repair_while as repair_bm25_while,
};
pub use run::{
    Interrupted, JobCtx, JobError, JobGuard, JobOutcome, JobSlot, JobSpec, run_async, run_blocking,
};

/// The project a per-project job works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: String,
    pub root: PathBuf,
}
