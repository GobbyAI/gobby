use std::time::Duration;

use super::{HostInfo, HostSupervisor};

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
        HostRecord::default()
    }
}
