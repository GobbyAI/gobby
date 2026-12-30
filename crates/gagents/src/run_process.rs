//! What stopping a run's own process needs from this machine, as `kill_agent` in
//! `src/gobby/agents/kill.py`. Dormant: no production caller yet.

use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::termination_requests::KillSignal;
use crate::unhealthy::process::{AgentProcess, ProcessTable};

/// How long a process that got SIGTERM may take before it is killed.
pub const TERM_GRACE: Duration = Duration::from_secs(5);

/// What a signal to a run's process did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalOutcome {
    Sent,
    /// The process ended before the signal reached it.
    Gone,
    /// The pid is not provably the run's process any more, so nothing was sent.
    Unproven,
    /// The operating system does not let this daemon signal it.
    Denied,
}

/// The process table as a stop uses it.
pub trait RunProcesses: ProcessTable {
    /// The pids whose arguments name `session`.
    fn naming(&self, session: Uuid) -> Vec<i32>;

    /// The process group that a signal to `pid` reaches. `None` when it cannot be read or is
    /// the daemon's own.
    fn group(&self, pid: i32) -> Option<i32>;

    /// Sends `signal` to the process's whole group, only while the pid is still the run's
    /// process and started at `started`. In the daemon's own group it reaches the process
    /// alone.
    fn signal_group(
        &self,
        process: &AgentProcess<'_>,
        started: f64,
        signal: KillSignal,
    ) -> SignalOutcome;
}

/// The processes a stop may signal, and how long it waits between SIGTERM and SIGKILL.
#[derive(Clone, Copy)]
pub struct Processes<'a> {
    pub table: &'a dyn RunProcesses,
    pub grace: Duration,
}

/// Where the pid of a run's process came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundVia {
    /// The run row.
    Run,
    /// The session's terminal context.
    TerminalContext,
    /// The only process that names the session.
    Search,
    /// The highest verified pid of several that name the session.
    SearchOfSeveral,
}

impl FoundVia {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Run => "db",
            Self::TerminalContext => "terminal_context",
            Self::Search => "pgrep",
            Self::SearchOfSeveral => "pgrep_disambiguated",
        }
    }
}

/// What became of the process of a run that was stopped without its terminal host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStop {
    Signalled {
        pid: i32,
        signal: KillSignal,
        found_via: FoundVia,
    },
    AlreadyDead {
        pid: i32,
    },
    DiedDuringSignal,
    /// No process was found for the run.
    NoTarget,
}

impl ProcessStop {
    /// What the tool answers about the process.
    #[must_use]
    pub fn answer(self) -> Value {
        match self {
            Self::Signalled {
                pid,
                signal,
                found_via,
            } => {
                let signal = signal.name();
                json!({
                    "success": true,
                    "message": format!("Sent SIG{signal} to PID {pid}"),
                    "pid": pid,
                    "signal": signal,
                    "found_via": found_via.name(),
                })
            }
            Self::AlreadyDead { pid } => json!({
                "success": true,
                "message": format!("Process {pid} already dead"),
                "already_dead": true,
            }),
            Self::DiedDuringSignal => json!({
                "success": true,
                "message": "Process died during signal",
                "already_dead": true,
            }),
            Self::NoTarget => json!({
                "success": false,
                "error": "No target PID found",
                "error_code": "no_target_pid",
            }),
        }
    }
}
