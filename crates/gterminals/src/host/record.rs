use std::sync::{MutexGuard, PoisonError};
use std::time::Duration;

use super::{HostInfo, HostSupervisor, Inner};

/// What the supervisor learned and did while it kept a host running.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostRecord {
    /// The host seen last. It stays after the host is lost.
    pub last: Option<HostInfo>,
    /// The frame protocol that host reported.
    pub frame_protocol_version: Option<u32>,
    pub capabilities: Vec<String>,
    /// Hosts this supervisor started; an adopted host is not counted.
    pub spawned: u64,
    /// The pause before the next attempt; zero while the host answers.
    pub backoff: Duration,
}

impl HostSupervisor {
    pub fn record(&self) -> HostRecord {
        self.inner.recorded().clone()
    }
}

impl Inner {
    fn recorded(&self) -> MutexGuard<'_, HostRecord> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(unix)]
    pub(super) fn record_ready(&self, info: &HostInfo) {
        let mut record = self.recorded();
        record.last = Some(info.clone());
        record.backoff = Duration::ZERO;
    }

    #[cfg(unix)]
    pub(super) fn record_backoff(&self, delay: Duration) {
        self.recorded().backoff = delay;
    }

    #[cfg(unix)]
    pub(super) fn record_spawn(&self) {
        self.recorded().spawned += 1;
    }

    #[cfg(unix)]
    pub(super) fn record_greeting(&self, frame_protocol: Option<u32>, capabilities: &[String]) {
        let mut record = self.recorded();
        record.frame_protocol_version = frame_protocol;
        record.capabilities = capabilities.to_vec();
    }
}
