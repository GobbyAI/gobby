//! Native seat proofs: the OS evidence that a CLI runs in a native pane's shell.
//!
//! A Codex TUI resumed in place carries no argv thread key, so its hooks cannot name
//! their pane. These proofs let the daemon recheck a saved seat, or find the one
//! native pane whose shell runs the CLI in the foreground, without trusting anything
//! the hook supplies. Every value comes from the kernel through a [`SeatProbe`].

use gobby_core::process_identity::table::{EnvironmentMatch, TerminalFacts};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::repository::{Backend, State, Terminal};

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
    /// Whether one argument of the command line is exactly `argument`.
    fn argv_has(&self, pid: u32, argument: &str) -> Result<bool, ProbeError>;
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
pub fn inspect_foreground(probe: &dyn SeatProbe, context: &Map<String, Value>) -> Foreground {
    let (Some(pid), Some(expected)) = (recorded_pid(context), recorded_create_time(context)) else {
        return Foreground::Ownerless;
    };
    let created_at = match probe.start_time(pid) {
        Ok(created_at) => created_at,
        Err(ProbeError::Gone) => return Foreground::Ownerless,
        Err(ProbeError::Unreadable) => return Foreground::Indeterminate,
    };
    if (created_at - expected).abs() >= 1.0 {
        return Foreground::Ownerless;
    }
    let facts = match probe.terminal_facts(pid) {
        Ok(facts) => facts,
        Err(ProbeError::Gone) => return Foreground::Ownerless,
        Err(ProbeError::Unreadable) => return Foreground::Indeterminate,
    };
    if facts.foreground_group == Some(facts.pgid) && facts.pgid > 0 {
        Foreground::Owned { pid, created_at }
    } else {
        Foreground::Ownerless
    }
}

/// The CLI pid and start time a terminal context records, normalized as Python's
/// `_normalized_parent_pid` and `_recorded_create_time` do, or `None` when either is invalid.
pub fn recorded_cli(context: &Map<String, Value>) -> Option<(u32, f64)> {
    Some((recorded_pid(context)?, recorded_create_time(context)?))
}

/// `parent_pid` as Python's `_normalized_parent_pid` accepts it: a positive integer or a
/// string of ASCII digits, never a bool.
pub fn recorded_pid(context: &Map<String, Value>) -> Option<u32> {
    let pid = match context.get("parent_pid")? {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse().ok()?
        }
        _ => return None,
    };
    u32::try_from(pid).ok().filter(|&pid| pid > 0)
}

/// `parent_create_time` as Python's `_recorded_create_time` accepts it: a number or a
/// numeric string, finite and positive, never a bool.
fn recorded_create_time(context: &Map<String, Value>) -> Option<f64> {
    let time = match context.get("parent_create_time")? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (time.is_finite() && time > 0.0).then_some(time)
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
    probe: &dyn SeatProbe,
    pid: u32,
    source: &str,
) -> Result<(), CliRefusal> {
    let name = probe.name(pid).map_err(|_| CliRefusal::Unreadable)?;
    let app_server = probe
        .argv_has(pid, "app-server")
        .map_err(|_| CliRefusal::Unreadable)?;
    if name == source && !app_server {
        return Ok(());
    }
    Err(CliRefusal::Mismatch(format!(
        "Expected foreground {source} CLI; observed {}.",
        python_repr(&name)
    )))
}

/// Python's `repr` of a string, for the reason text Python reports.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for character in text.chars() {
        match character {
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            character if character == quote => {
                repr.push('\\');
                repr.push(character);
            }
            character if character.is_control() => {
                repr.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => repr.push(character),
        }
    }
    repr.push(quote);
    repr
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
pub fn eligible(row: &Terminal, session: &SeatSession) -> bool {
    row.state == State::Live
        && row.backend == Backend::Native
        && row.machine_id == session.machine_id
        && row.project_id == session.project_id
        && row.agent_run_id.is_none()
        && row
            .host_epoch
            .as_deref()
            .is_some_and(|epoch| !epoch.is_empty())
}

/// Prove that the CLI at `cli_pid` runs in `row`'s native shell, and return exactly the
/// [`SEAT_KEYS`] context to record, or `None`.
pub fn seat_context(
    probe: &dyn SeatProbe,
    session: &SeatSession,
    row: &Terminal,
    cli_pid: u32,
) -> Option<Map<String, Value>> {
    let terminal_id = row.id.to_string();
    if probe.environment_match(cli_pid, "GOBBY_TERMINAL_ID", &terminal_id)
        != EnvironmentMatch::Match
    {
        return None;
    }
    let epoch_agrees = match session.terminal_context.get("gobby_host_epoch") {
        None | Some(Value::Null) => true,
        Some(Value::String(stored)) => row.host_epoch.as_deref() == Some(stored.as_str()),
        Some(_) => false,
    };
    if !epoch_agrees {
        return None;
    }
    let process = row.process.as_ref().and_then(Value::as_object);
    let shell = process
        .and_then(|process| process.get("pgid"))
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid > 0)?;
    if !probe.ancestors(cli_pid).ok()?.contains(&shell) {
        return None;
    }
    let recorded_start = match process.and_then(|process| process.get("start_time")) {
        Some(Value::Number(number)) => number.as_f64()?,
        _ => return None,
    };
    if (probe.start_time(shell).ok()? - recorded_start).abs() >= 1.0 {
        return None;
    }
    let tty = probe.terminal_facts(cli_pid).ok()?.tty?;
    let shell_tty = probe.terminal_facts(shell).ok()?.tty?;
    if tty.is_empty() || tty != shell_tty {
        return None;
    }
    let pane_ref = probe
        .environment_value(cli_pid, "GOBBY_PANE_REF")
        .ok()?
        .map_or(Value::Null, Value::String);
    let mut context = Map::new();
    context.insert("parent_pid".into(), Value::from(cli_pid));
    context.insert(
        "parent_create_time".into(),
        Value::from(probe.start_time(cli_pid).ok()?),
    );
    context.insert(
        "parent_name".into(),
        Value::String(probe.name(cli_pid).ok()?),
    );
    context.insert("tty".into(), Value::String(tty));
    context.insert("gobby_terminal_id".into(), Value::String(terminal_id));
    context.insert("gobby_pane_ref".into(), pane_ref);
    context.insert(
        "gobby_host_epoch".into(),
        row.host_epoch.clone().map_or(Value::Null, Value::String),
    );
    Some(context)
}

/// The one candidate, or `None` when there are none or several.
pub fn single_candidate<T>(mut candidates: Vec<T>) -> Option<T> {
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
