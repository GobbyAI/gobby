//! Whether a recorded pid is still the run's provider process, `inspect_agent_process_identity`
//! in `src/gobby/agents/kill.py`, and the signal bound to that answer.

use uuid::Uuid;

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

/// This machine's process table.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn inspect(&self, _process: &AgentProcess<'_>) -> ProcessIdentity {
        ProcessIdentity::Mismatched
    }

    fn running(&self, _pid: i32, _started: f64) -> bool {
        false
    }

    fn signal(&self, _process: &AgentProcess<'_>, _started: f64, _force: bool) -> bool {
        false
    }
}
