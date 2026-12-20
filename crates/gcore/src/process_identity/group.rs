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

use std::io;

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
    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()>;
    /// The caller's own group, its own pid and every ancestor's pid.
    fn own_lineage(&self) -> Vec<u32>;
}

/// The real process table and `killpg`.
pub struct System;

/// The most ancestors [`System::own_lineage`] walks; a longer chain is a loop.
const MAX_ANCESTORS: usize = 64;

impl GroupSystem for System {
    fn start_time(&self, pid: u32) -> Option<f64> {
        super::table::start_time(pid)
    }

    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()> {
        let pgid =
            libc::pid_t::try_from(pgid).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let signal = match signal {
            Signal::Probe => 0,
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: killpg takes plain integers; the callers here pass only a pgid that
        // `usable` admitted.
        if unsafe { libc::killpg(pgid, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn own_lineage(&self) -> Vec<u32> {
        // SAFETY: getpgrp reads the caller's own group and cannot fail.
        let group = unsafe { libc::getpgrp() };
        let mut lineage: Vec<u32> = u32::try_from(group).into_iter().collect();
        let mut pid = std::process::id();
        lineage.push(pid);
        for _ in 0..MAX_ANCESTORS {
            match super::process_info(pid).and_then(|info| info.parent) {
                Some(parent) if parent > 1 && !lineage.contains(&parent) => {
                    lineage.push(parent);
                    pid = parent;
                }
                _ => break,
            }
        }
        lineage
    }
}

/// Whether `killpg(pgid, 0)` found a member.
enum Members {
    Some,
    None,
    Unknown,
}

fn members(system: &dyn GroupSystem, pgid: u32) -> Members {
    match system.killpg(pgid, Signal::Probe) {
        Ok(()) => Members::Some,
        Err(error) => match error.raw_os_error() {
            Some(libc::EPERM) => Members::Some,
            Some(libc::ESRCH) => Members::None,
            _ => Members::Unknown,
        },
    }
}

/// The pgid as a group this code may check: an integer above 1 that `pid_t` holds, outside
/// the caller's lineage and `refuse`.
fn usable(system: &dyn GroupSystem, pgid: i64, refuse: &[u32]) -> Option<u32> {
    let pgid = u32::try_from(pgid).ok()?;
    if pgid <= 1 || libc::pid_t::try_from(pgid).is_err() || refuse.contains(&pgid) {
        return None;
    }
    (!system.own_lineage().contains(&pgid)).then_some(pgid)
}

/// The answer for a group whose leader has exited or cannot be read.
fn leaderless(system: &dyn GroupSystem, pgid: u32) -> GroupSignal {
    match members(system, pgid) {
        Members::None => GroupSignal::Dead,
        Members::Some => GroupSignal::LeaderGone,
        Members::Unknown => GroupSignal::NotProven,
    }
}

/// The recorded group's state. `born` answers whether a leader start time read from the
/// table is the recorded one; `refuse` names more pids whose groups are never touched.
pub fn recorded_group(pgid: i64, born: &dyn Fn(f64) -> bool, refuse: &[u32]) -> GroupState {
    recorded_group_with(&System, pgid, born, refuse)
}

/// [`recorded_group`] over `system`.
pub fn recorded_group_with(
    system: &dyn GroupSystem,
    pgid: i64,
    born: &dyn Fn(f64) -> bool,
    refuse: &[u32],
) -> GroupState {
    let Some(pgid) = usable(system, pgid, refuse) else {
        return GroupState::Unprovable;
    };
    let leader = system.start_time(pgid).map(born);
    match (leader, members(system, pgid)) {
        (_, Members::None) => GroupState::Dead,
        (_, Members::Unknown) => GroupState::Unprovable,
        // The pgid was recycled: a live group that is not ours proves nothing about ours.
        (Some(false), Members::Some) => GroupState::Unprovable,
        (Some(true) | None, Members::Some) => GroupState::Alive,
    }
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
    system: &dyn GroupSystem,
    pgid: i64,
    born: &dyn Fn(f64) -> bool,
    refuse: &[u32],
    force: bool,
) -> GroupSignal {
    let Some(pgid) = usable(system, pgid, refuse) else {
        return GroupSignal::NotProven;
    };
    match system.start_time(pgid) {
        None => return leaderless(system, pgid),
        Some(start) if !born(start) => return GroupSignal::NotProven,
        Some(_) => {}
    }
    match members(system, pgid) {
        Members::None => return GroupSignal::Dead,
        Members::Unknown => return GroupSignal::NotProven,
        Members::Some => {}
    }
    // Read again immediately before killpg; the residual gap is named in the header.
    match system.start_time(pgid) {
        None => return leaderless(system, pgid),
        Some(start) if !born(start) => return GroupSignal::NotProven,
        Some(_) => {}
    }
    let signal = if force { Signal::Kill } else { Signal::Term };
    match system.killpg(pgid, signal) {
        Ok(()) => GroupSignal::Sent,
        Err(error) => match error.raw_os_error() {
            Some(libc::EPERM) => GroupSignal::Denied,
            Some(libc::ESRCH) => match members(system, pgid) {
                Members::None => GroupSignal::Dead,
                Members::Some | Members::Unknown => GroupSignal::NotProven,
            },
            _ => GroupSignal::NotProven,
        },
    }
}
