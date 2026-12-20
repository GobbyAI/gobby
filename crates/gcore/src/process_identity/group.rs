//! A recorded process group, proven before it is signalled, as `_await_group_exit`,
//! `_group_alive` and `reap_recorded_process` in `src/gobby/terminals/host_reap.py` treat a
//! terminal's group.
//!
//! The record is a pgid and its leader's start time; the leader is the process whose pid is
//! the pgid. The group is checked with `killpg(pgid, 0)`: only `ESRCH` proves it empty, and
//! `EPERM` means a member exists. A group lives after its leader, so an exited leader with
//! members left is alive.
//!
//! A signal goes only to a group whose leader still reads the recorded start time, read
//! again immediately before `killpg`. A leader that has exited or cannot be read leaves no
//! identity to check, so its group is never signalled; Python signals it by pgid
//! (named difference P1). Refused outright, never signalled: a pgid that is not an integer
//! above 1, the caller's own group, a group led by the caller or one of its ancestors, and
//! any pid the caller names (the terminal host's, when it is known).
//!
//! Zombie leader: a group holding only an unreaped zombie leader. The table reads its start
//! time equal to the record (Linux, and macOS since GREEN 5148), so the signal is sent; an
//! unreaped zombie cannot be recycled, and the group stays alive until the reap. A zombie
//! whose start time cannot be read is a leader that cannot be read: nothing is sent.
//!
//! Residual gap: between the start-time read and `killpg` the leader can exit and its pid
//! be reused as a new group's pgid. Linux pidfd cannot signal a group, so the gap stays, as
//! it does for Python and for `signal_verified_unix_process` on Darwin.

/// What a recorded group is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// A process is in the group.
    Alive,
    /// No process is in the group.
    Dead,
    /// The record cannot be checked, or names a refused group.
    Unprovable,
}

/// What a signal to a recorded group did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSignal {
    /// The leader read its recorded start time immediately before `killpg`, which
    /// delivered the signal.
    Sent,
    /// The group was empty, so nothing was sent.
    Dead,
    /// The leader matched and `killpg` answered `EPERM`.
    Denied,
    /// Members remain but the leader has exited or cannot be read; nothing was sent.
    LeaderGone,
    /// The record is unusable or refused, or the leader's start time differs; nothing was
    /// sent.
    NotProven,
}

/// A signal `killpg` sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Signal 0: checks for a member and delivers nothing.
    Probe,
    Term,
    Kill,
}

/// The process table and `killpg`, as the group checks reach them.
pub trait GroupSystem: Send + Sync {
    /// The process's start time in seconds since the epoch, or `None` when it cannot be
    /// read.
    fn start_time(&self, pid: u32) -> Option<f64>;
    /// `killpg(pgid, signal)`.
    fn killpg(&self, pgid: u32, signal: Signal) -> std::io::Result<()>;
    /// The caller's own group, its own pid and every ancestor's pid.
    fn own_lineage(&self) -> Vec<u32>;
}

/// The real process table and `killpg`.
pub struct System;

impl GroupSystem for System {
    fn start_time(&self, _pid: u32) -> Option<f64> {
        unimplemented!("GREEN 5114")
    }

    fn killpg(&self, _pgid: u32, _signal: Signal) -> std::io::Result<()> {
        unimplemented!("GREEN 5114")
    }

    fn own_lineage(&self) -> Vec<u32> {
        unimplemented!("GREEN 5114")
    }
}

/// The recorded group's state. `born` answers whether a leader start time read from the
/// table is the recorded one; `refuse` names more pids whose groups are never touched.
pub fn recorded_group(pgid: i64, born: &dyn Fn(f64) -> bool, refuse: &[u32]) -> GroupState {
    recorded_group_with(&System, pgid, born, refuse)
}

/// [`recorded_group`] over `system`.
pub fn recorded_group_with(
    _system: &dyn GroupSystem,
    _pgid: i64,
    _born: &dyn Fn(f64) -> bool,
    _refuse: &[u32],
) -> GroupState {
    unimplemented!("GREEN 5114")
}

/// Sends SIGTERM, or SIGKILL when `force`, to the recorded group, only after its leader
/// reads the recorded start time immediately before `killpg`.
pub fn signal_recorded_group(
    pgid: i64,
    born: &dyn Fn(f64) -> bool,
    refuse: &[u32],
    force: bool,
) -> GroupSignal {
    signal_recorded_group_with(&System, pgid, born, refuse, force)
}

/// [`signal_recorded_group`] over `system`.
pub fn signal_recorded_group_with(
    _system: &dyn GroupSystem,
    _pgid: i64,
    _born: &dyn Fn(f64) -> bool,
    _refuse: &[u32],
    _force: bool,
) -> GroupSignal {
    unimplemented!("GREEN 5114")
}
