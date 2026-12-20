//! Native seat proofs: the OS evidence that a CLI runs in a native pane's shell.
//!
//! A Codex TUI resumed in place carries no argv thread key, so its hooks cannot name
//! their pane. These proofs let the daemon recheck a saved seat, or find the one
//! native pane whose shell runs the CLI in the foreground, without trusting anything
//! the hook supplies. Every value comes from the kernel through a [`SeatProbe`].

use gobby_core::process_identity::table::{EnvironmentMatch, TerminalFacts};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::repository::Terminal;

/// The keys a verified seat writes into the session's terminal context, and no others.
pub const SEAT_KEYS: [&str; 7] = [
    "parent_pid",
    "parent_create_time",
    "parent_name",
    "tty",
    "gobby_terminal_id",
    "gobby_pane_ref",
    "gobby_host_epoch",
];

/// Why a process fact could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeError {
    /// The kernel definitely reports no such process.
    Gone,
    /// Permission or another OS error: the fact is unknown.
    Unreadable,
}

/// The process facts the proofs read. Implementations return only the selected
/// values; neither the full environment nor the full command line leaves the probe.
pub trait SeatProbe: Send + Sync {
    /// Start time in seconds since the Unix epoch.
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError>;
    /// The short process name.
    fn name(&self, pid: u32) -> Result<String, ProbeError>;
    /// Whether any argument of the command line contains `needle`.
    fn cmdline_contains(&self, pid: u32, needle: &str) -> Result<bool, ProbeError>;
    /// Whether the process environment holds `name` at `expected`.
    fn environment_match(&self, pid: u32, name: &str, expected: &str) -> EnvironmentMatch;
    /// The value of one environment variable, `None` when unset.
    fn environment_value(&self, pid: u32, name: &str) -> Result<Option<String>, ProbeError>;
    /// Every ancestor pid, nearest first.
    fn ancestors(&self, pid: u32) -> Result<Vec<u32>, ProbeError>;
    /// The process group, foreground group and controlling terminal.
    fn terminal_facts(&self, pid: u32) -> Result<TerminalFacts, ProbeError>;
}

/// Foreground ownership of the CLI recorded in a session's terminal context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Foreground {
    /// The recorded CLI runs and its group holds its terminal's foreground.
    Owned { pid: u32, created_at: f64 },
    /// No recorded CLI owns a foreground.
    Ownerless,
    /// The process could not be inspected.
    Indeterminate,
}

/// Check the recorded `parent_pid` and `parent_create_time` against the live process
/// and its terminal's foreground group.
pub fn inspect_foreground(_probe: &dyn SeatProbe, _context: &Map<String, Value>) -> Foreground {
    Foreground::Indeterminate
}

/// Why the foreground process is not the session's CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliRefusal {
    /// Another program holds the foreground; carries the operator-facing reason.
    Mismatch(String),
    /// The process name or command line could not be read.
    Unreadable,
}

/// Require the foreground process to be the session's own CLI, never a shared app-server.
pub fn foreground_cli_check(
    _probe: &dyn SeatProbe,
    _pid: u32,
    _source: &str,
) -> Result<(), CliRefusal> {
    Err(CliRefusal::Unreadable)
}

/// The session fields the proofs compare.
#[derive(Debug, Clone, PartialEq)]
pub struct SeatSession {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: String,
    pub external_id: String,
    pub status: Option<String>,
    pub session_type: String,
    pub terminal_context: Map<String, Value>,
}

/// Whether `row` is a live native pane of the session's machine and project that no
/// agent run owns and whose host epoch is known.
pub fn eligible(_row: &Terminal, _session: &SeatSession) -> bool {
    false
}

/// Prove that the CLI at `cli_pid` runs in `row`'s native shell, and return exactly the
/// [`SEAT_KEYS`] context to record, or `None`.
pub fn seat_context(
    _probe: &dyn SeatProbe,
    _session: &SeatSession,
    _row: &Terminal,
    _cli_pid: u32,
) -> Option<Map<String, Value>> {
    None
}

/// The one candidate, or `None` when there are none or several.
pub fn single_candidate<T>(_candidates: Vec<T>) -> Option<T> {
    None
}

#[cfg(test)]
mod tests;
