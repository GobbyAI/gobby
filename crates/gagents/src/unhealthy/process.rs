//! Whether a recorded pid is still the run's provider process, `inspect_agent_process_identity`
//! in `src/gobby/agents/kill.py`, and the signal bound to that answer.

use gobby_core::process_identity::table::{self, EnvironmentMatch};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, Signal, getpgid, getpgrp, kill_process, kill_process_group};
use uuid::Uuid;

use crate::run_process::{RunProcesses, SignalOutcome};
use crate::termination_requests::KillSignal;

/// The process a run recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentProcess<'a> {
    pub pid: i32,
    pub provider: &'a str,
    /// `None` when the run has no child session, which leaves the identity unverifiable.
    pub session: Option<Uuid>,
}

/// What the process table says about a run's process.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProcessIdentity {
    /// The run's own process, and when it started in seconds since the Unix epoch.
    Matched { started: f64 },
    /// A live process that is not the run's.
    Mismatched,
    /// No live process holds the pid.
    Exited,
    /// Nothing could be proven either way.
    Unverifiable,
}

/// The operating system's process table, as the sweep uses it.
pub trait ProcessTable: Send + Sync {
    fn inspect(&self, process: &AgentProcess<'_>) -> ProcessIdentity;

    /// Whether the process that started at `started` still holds the pid. One that exists and
    /// cannot be inspected counts as running.
    fn running(&self, pid: i32, started: f64) -> bool;

    /// Send SIGTERM, or SIGKILL with `force`, only while the pid is still the run's process
    /// and started at `started`. Returns whether the signal was sent.
    fn signal(&self, process: &AgentProcess<'_>, started: f64, force: bool) -> bool;
}

/// The variable that a spawn gives a provider whose arguments do not name its session.
const SESSION_VARIABLE: &str = "GOBBY_SESSION_ID";

/// A pid that can be a run's process. Zero and the negatives name process groups to `kill`,
/// one is init, and our own is this daemon, so none of them is ever read or signalled.
fn run_pid(pid: i32) -> Option<u32> {
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1 && *pid != std::process::id())
}

/// The identity of a live process, from its arguments and then its environment.
fn identity(pid: u32, process: &AgentProcess<'_>, started: f64) -> ProcessIdentity {
    let Some(session) = process.session.filter(|_| !process.provider.is_empty()) else {
        return ProcessIdentity::Unverifiable;
    };
    let Some(arguments) = table::cmdline(pid) else {
        return ProcessIdentity::Unverifiable;
    };
    let arguments = arguments.join(" ");
    if !arguments
        .to_lowercase()
        .contains(&process.provider.to_lowercase())
    {
        return ProcessIdentity::Mismatched;
    }
    let session = session.to_string();
    if arguments.contains(&format!("session-id {session}")) {
        return ProcessIdentity::Matched { started };
    }
    match table::environment_match(pid, SESSION_VARIABLE, &session) {
        EnvironmentMatch::Match => ProcessIdentity::Matched { started },
        EnvironmentMatch::Different => ProcessIdentity::Mismatched,
        EnvironmentMatch::Gone => ProcessIdentity::Exited,
        EnvironmentMatch::Unreadable => ProcessIdentity::Unverifiable,
    }
}

/// Whether a signal must not go to `group` as a whole: this daemon is in it, or it is init's,
/// which `kill` reads as every process.
#[cfg(unix)]
fn alone(group: Pid) -> bool {
    group == getpgrp() || group == Pid::INIT
}

#[cfg(unix)]
impl From<KillSignal> for Signal {
    fn from(signal: KillSignal) -> Self {
        match signal {
            KillSignal::Term => Self::TERM,
            KillSignal::Kill => Self::KILL,
            KillSignal::Int => Self::INT,
            KillSignal::Hup => Self::HUP,
            KillSignal::Quit => Self::QUIT,
        }
    }
}

/// This machine's process table.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn inspect(&self, process: &AgentProcess<'_>) -> ProcessIdentity {
        let Some(pid) = run_pid(process.pid) else {
            return ProcessIdentity::Unverifiable;
        };
        let before = table::start_time(pid);
        let found = before.map_or(ProcessIdentity::Unverifiable, |started| {
            identity(pid, process, started)
        });
        // What was read counts only if one live process held the pid throughout.
        if !table::is_alive(pid) {
            ProcessIdentity::Exited
        } else if table::start_time(pid) == before {
            found
        } else {
            ProcessIdentity::Unverifiable
        }
    }

    fn running(&self, pid: i32, started: f64) -> bool {
        u32::try_from(pid).is_ok_and(|pid| {
            table::is_alive(pid) && table::start_time(pid).is_none_or(|holding| holding == started)
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn signal(&self, process: &AgentProcess<'_>, started: f64, force: bool) -> bool {
        run_pid(process.pid).is_some_and(|pid| {
            gobby_core::process_identity::signal_verified_unix_process(pid, force, || {
                self.inspect(process) == ProcessIdentity::Matched { started }
            })
        })
    }

    /// No signal can be bound to a verified process here, so none is sent.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn signal(&self, _process: &AgentProcess<'_>, _started: f64, _force: bool) -> bool {
        false
    }
}

impl RunProcesses for SystemProcesses {
    fn naming(&self, session: Uuid) -> Vec<i32> {
        let named = format!("session-id {session}");
        let pids = table::process_ids().unwrap_or_default();
        pids.into_iter()
            .filter_map(|pid| i32::try_from(pid).ok())
            .filter(|pid| {
                run_pid(*pid)
                    .and_then(table::cmdline)
                    .is_some_and(|arguments| arguments.join(" ").contains(&named))
            })
            .collect()
    }

    #[cfg(unix)]
    fn group(&self, pid: i32) -> Option<i32> {
        run_pid(pid)?;
        let group = getpgid(Pid::from_raw(pid)).ok()?;
        (!alone(group)).then_some(group.as_raw_nonzero().get())
    }

    #[cfg(not(unix))]
    fn group(&self, _pid: i32) -> Option<i32> {
        None
    }

    #[cfg(unix)]
    fn signal_group(
        &self,
        process: &AgentProcess<'_>,
        started: f64,
        signal: KillSignal,
    ) -> SignalOutcome {
        let Some(pid) = run_pid(process.pid).and_then(|_| Pid::from_raw(process.pid)) else {
            return SignalOutcome::Unproven;
        };
        let group = getpgid(Some(pid));
        // The start time binds the group just read to this process.
        match self.inspect(process) {
            ProcessIdentity::Matched { started: holding } if holding == started => {}
            ProcessIdentity::Exited => return SignalOutcome::Gone,
            _ => return SignalOutcome::Unproven,
        }
        let sent = group.and_then(|group| {
            if alone(group) {
                kill_process(pid, signal.into())
            } else {
                kill_process_group(group, signal.into())
            }
        });
        match sent {
            Ok(()) => SignalOutcome::Sent,
            Err(Errno::SRCH) => SignalOutcome::Gone,
            // macOS answers EPERM for a group whose last process has just exited.
            Err(Errno::PERM) if self.inspect(process) == ProcessIdentity::Exited => {
                SignalOutcome::Gone
            }
            Err(Errno::PERM) => SignalOutcome::Denied,
            Err(_) => SignalOutcome::Unproven,
        }
    }

    /// As [`ProcessTable::signal`], nothing is sent here.
    #[cfg(not(unix))]
    fn signal_group(
        &self,
        _process: &AgentProcess<'_>,
        _started: f64,
        _signal: KillSignal,
    ) -> SignalOutcome {
        SignalOutcome::Unproven
    }
}
