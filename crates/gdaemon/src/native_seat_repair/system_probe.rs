//! The seat probe over this host's process table.
//!
//! Every read is a bounded local syscall, so the repair runs it inline as SessionStart
//! does. Start times come from gcore's typed `process_state` for every pid, as psutil's
//! `create_time` does in Python. Only a kernel answer that no process runs, a zombie or
//! an absent pid, is `Gone`; every other failed read is `Unreadable`, which refuses.

use gobby_core::process_identity::table::{
    self, EnvironmentMatch, EnvironmentValue, ProcessState, TerminalFacts,
};
use gobby_core::process_identity::{process_birth_identity, process_info};
use gobby_terminals::native_seat::{ProbeError, SeatProbe};

/// Reads seat facts from the kernel.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe;

/// The start time, or why there is none.
fn started(state: ProcessState) -> Result<f64, ProbeError> {
    match state {
        ProcessState::Running(started) => Ok(started),
        ProcessState::Zombie | ProcessState::Absent => Err(ProbeError::Gone),
        ProcessState::Unreadable => Err(ProbeError::Unreadable),
    }
}

/// Why another read of `pid` failed: `Gone` only when the kernel says no process runs.
fn failed(pid: u32) -> ProbeError {
    started(table::process_state(pid)).map_or_else(|error| error, |_| ProbeError::Unreadable)
}

impl SeatProbe for SystemProbe {
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError> {
        started(table::process_state(pid))
    }

    fn name(&self, pid: u32) -> Result<String, ProbeError> {
        process_birth_identity(pid)
            .map(|birth| birth.name)
            .ok_or_else(|| failed(pid))
    }

    fn argv_has(&self, pid: u32, argument: &str) -> Result<bool, ProbeError> {
        table::cmdline(pid)
            .map(|argv| argv.iter().any(|item| item == argument))
            .ok_or_else(|| failed(pid))
    }

    fn environment_match(&self, pid: u32, name: &str, expected: &str) -> EnvironmentMatch {
        table::environment_match(pid, name, expected)
    }

    fn environment_value(&self, pid: u32, name: &str) -> Result<Option<String>, ProbeError> {
        match table::identity_variable(pid, name) {
            EnvironmentValue::Set(value) => Ok(Some(value)),
            EnvironmentValue::Unset => Ok(None),
            EnvironmentValue::Gone => Err(ProbeError::Gone),
            EnvironmentValue::Unreadable => Err(ProbeError::Unreadable),
        }
    }

    /// psutil's `parents()`: each step follows the parent pid, and stops where the parent
    /// is gone or started after its child, which means the pid was reused.
    fn ancestors(&self, pid: u32) -> Result<Vec<u32>, ProbeError> {
        let mut child = pid;
        let mut parent = process_info(pid).ok_or_else(|| failed(pid))?.parent;
        let mut ancestors = Vec::new();
        while let Some(next) = parent.filter(|next| !ancestors.contains(next) && *next != pid) {
            let (Some(child_start), Some(start)) =
                (table::start_time(child), table::start_time(next))
            else {
                break;
            };
            if start > child_start {
                break;
            }
            ancestors.push(next);
            child = next;
            parent = process_info(next).and_then(|info| info.parent);
        }
        Ok(ancestors)
    }

    fn terminal_facts(&self, pid: u32) -> Result<TerminalFacts, ProbeError> {
        table::terminal_facts(pid).ok_or_else(|| failed(pid))
    }
}

#[cfg(test)]
mod tests;
