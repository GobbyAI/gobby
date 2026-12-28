//! What health and startup progress say about the terminal host this daemon owns. Both carry
//! fixed texts; paths and raw errors go to the daemon log.

use std::sync::Arc;

use gobby_core::family::{StartupRecorder, degraded::DegradedServices};
use gobby_core::postgres_pool::Pool;
use gobby_terminals::host::{HostRecord, HostStatus};
use tokio::sync::watch;

use crate::front_door::health::GtermHostHealth;

#[cfg(test)]
mod tests;

pub(crate) struct HostHealth {
    pub status: watch::Receiver<HostStatus>,
    pub record: Box<dyn Fn() -> HostRecord + Send + Sync>,
    pub pool: Arc<Pool>,
}

impl HostHealth {
    /// The `gterm_host` block, with the terminals counted now. `None` when they cannot be.
    pub async fn snapshot(&self) -> Option<GtermHostHealth> {
        None
    }
}

/// Records the first outcome of the host's start as a startup step, and keeps the degraded
/// mark in step with the host until its supervisor is gone.
pub(crate) async fn follow_host(
    _status: watch::Receiver<HostStatus>,
    _startup: &dyn StartupRecorder,
    _degraded: &DegradedServices,
) {
}
