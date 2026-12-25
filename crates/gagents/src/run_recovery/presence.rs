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

/// This machine's answer for process group `pgid`: signal 0 to the group. A group id of 1 or
/// less names no single group, so it proves nothing.
#[must_use]
#[cfg(unix)]
pub fn os_group(pgid: i32) -> GroupState {
    if pgid <= 1 {
        return GroupState::Unknown;
    }
    let Some(pid) = rustix::process::Pid::from_raw(pgid) else {
        return GroupState::Unknown;
    };
    match rustix::process::test_kill_process_group(pid) {
        Ok(()) | Err(rustix::io::Errno::PERM) => GroupState::Alive,
        Err(rustix::io::Errno::SRCH) => GroupState::Dead,
        Err(_) => GroupState::Unknown,
    }
}

/// No trusted process-group observation is available on this platform.
#[must_use]
#[cfg(not(unix))]
pub fn os_group(_pgid: i32) -> GroupState {
    GroupState::Unknown
}

/// This machine's uptime, counting sleep: `CLOCK_BOOTTIME` on Linux, and `CLOCK_MONOTONIC` on
/// macOS, which keeps counting while the machine sleeps.
#[must_use]
#[cfg(unix)]
pub fn os_uptime() -> Option<Duration> {
    #[cfg(target_os = "linux")]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(not(target_os = "linux"))]
    let clock = rustix::time::ClockId::Monotonic;
    let now = rustix::time::clock_gettime(clock);
    let seconds = u64::try_from(now.tv_sec).ok()?;
    let nanos = u32::try_from(now.tv_nsec).ok()?;
    Some(Duration::new(seconds, nanos))
}

/// No trusted boot-time observation is available on this platform.
#[must_use]
#[cfg(not(unix))]
pub fn os_uptime() -> Option<Duration> {
    None
}
