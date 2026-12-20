//! How run recovery learns that an ended run's agent is gone: the host's answer about the
//! terminal attempt, the recorded process group, and a restart of this machine since the
//! attempt started.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::capture::RunTerminal;

/// What signalling a process group with no signal found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// No process is in the group.
    Dead,
    /// A process is in the group, or one exists that may not be signalled.
    Alive,
    /// No answer that proves either: an invalid group id or another error.
    Unknown,
}

/// A claim that recovery read and is about to lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPair {
    pub run_id: Uuid,
    pub task_id: Uuid,
    pub session_id: Uuid,
}

/// What recovery needs from the daemon and the operating system.
pub trait RecoveryPorts: Send + Sync {
    /// The run's terminal on this machine's host.
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_>;

    /// Whether process group `pgid` still has a member.
    fn group(&self, pgid: i32) -> GroupState;

    /// How long this machine has been up, counting sleep. `None` gives no restart proof.
    fn uptime(&self) -> Option<Duration>;

    /// Called after a pair is read and before its transaction takes the first lock.
    fn after_read<'a>(&'a self, _pair: &'a RecoveryPair) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

/// This machine's answer for process group `pgid`.
#[must_use]
pub fn os_group(_pgid: i32) -> GroupState {
    GroupState::Unknown
}

/// This machine's uptime, counting sleep.
#[must_use]
pub fn os_uptime() -> Option<Duration> {
    None
}
