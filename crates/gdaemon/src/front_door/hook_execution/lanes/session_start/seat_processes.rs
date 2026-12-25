//! The Codex processes a `/clear` may name as its seat, read from the kernel alone.
//!
//! Python scans every `codex` process and keeps the seat TUIs (terminal_context.py:548-568
//! and :592-604). It skips a process it cannot inspect; here a live one that could be in the
//! searched directory refuses the whole capture, because a hidden second seat would make a
//! guess look like a sole candidate.

use std::path::{Path, PathBuf};

use gobby_core::process_identity::table::{
    self, ProcessFacts, is_alive, process_facts, process_ids,
};
use gobby_core::process_identity::{ProcessBirthIdentity, process_birth_identity};
use gobby_ingress::sessions::seat_search::SeatProcess;

use crate::codex_thread_seat;

const CODEX: &str = "codex";
const APP_SERVER: &str = "app-server";
/// The first process: an orphan's parent, never a Codex one.
const INIT: u32 = 1;

// Why a capture proves no seat.
const NO_DIRECTORY: &str = "the hook's directory cannot be resolved";
const NO_PROCESSES: &str = "the process table cannot be read";
const HIDDEN_PROCESS: &str = "a live codex process that could be the seat cannot be read";
const REUSED_PID: &str = "a codex pid was reused while it was read";
/// Born after its child: the parent exited and another process took its pid.
const REUSED_PARENT: &str = "a seat's parent exited and its pid was reused";
/// Exited, or another user's process, such as the root `login` of a terminal that launches
/// Codex directly.
const HIDDEN_PARENT: &str = "a seat's parent cannot be read";

/// A Codex `/clear` hook's two paths. They narrow the search and never name a process.
pub struct ClearRollout<'a> {
    /// The new thread's rollout, read only under the configured transcript folders.
    pub path: &'a Path,
    pub cwd: &'a Path,
}

struct CodexProcess {
    pid: u32,
    facts: ProcessFacts,
    codex_parent: bool,
}

/// Every Codex process on this machine, with the canonical working directory searched for.
pub(super) struct SeatCapture {
    processes: Vec<CodexProcess>,
    pub(super) cwd: PathBuf,
}

impl SeatCapture {
    /// Reads the process table. `None` means a fact is missing, so no seat is proved; the log
    /// names which.
    pub(super) async fn take(cwd: &Path) -> Option<Self> {
        let cwd = cwd.to_owned();
        let capture = tokio::task::spawn_blocking(move || {
            let cwd = cwd.canonicalize().map_err(|_| NO_DIRECTORY)?;
            let processes = codex_processes(
                &cwd,
                process_ids().ok_or(NO_PROCESSES)?,
                process_birth_identity,
                process_facts,
                is_alive,
                table::cwd,
            )?;
            Ok(Self { processes, cwd })
        })
        .await
        .unwrap_or(Err(NO_PROCESSES));
        capture
            .inspect_err(|reason| tracing::warn!(reason, "No Codex seat is proved for the clear"))
            .ok()
    }

    pub(super) fn processes(&self) -> Vec<SeatProcess<'_>> {
        self.processes
            .iter()
            .map(|process| SeatProcess {
                pid: process.pid,
                facts: &process.facts,
                codex_parent: process.codex_parent,
                // A clear takes spawned seats too (terminal_context.py:515) and never reads
                // this. It is unproved here, so it stays set: that refuses a fresh seat.
                managed_run: true,
            })
            .collect()
    }
}

fn codex_processes(
    cwd: &Path,
    pids: Vec<u32>,
    birth: impl Fn(u32) -> Option<ProcessBirthIdentity>,
    facts: impl Fn(u32) -> Option<ProcessFacts>,
    alive: impl Fn(u32) -> bool,
    directory: impl Fn(u32) -> Option<PathBuf>,
) -> Result<Vec<CodexProcess>, &'static str> {
    let mut found = Vec::new();
    for pid in pids {
        // A process with no readable name is no candidate, as in Python.
        let Some(first) = birth(pid).filter(|birth| birth.name == CODEX) else {
            continue;
        };
        let Some(facts) = facts(pid) else {
            // Only an exit, or this same process in another directory, rules it out.
            let elsewhere = directory(pid).is_some_and(|directory| directory != cwd)
                && birth(pid).as_ref() == Some(&first);
            if elsewhere || !alive(pid) {
                continue;
            }
            return Err(HIDDEN_PROCESS);
        };
        if facts.birth != first {
            return Err(REUSED_PID);
        }
        if facts.argv.iter().any(|argument| argument == APP_SERVER) {
            continue;
        }
        let codex_parent = match birth(facts.parent_pid) {
            _ if facts.parent_pid <= INIT => false,
            // Born no later than its child, so it is the parent and not a reuse of its pid.
            Some(parent) if parent.created_at <= facts.birth.created_at => parent.name == CODEX,
            // Elsewhere, so no candidate: its directory already excludes it.
            _ if facts.cwd != cwd => true,
            Some(_) => return Err(REUSED_PARENT),
            None => return Err(HIDDEN_PARENT),
        };
        found.push(CodexProcess {
            pid,
            facts,
            codex_parent,
        });
    }
    Ok(found)
}

/// Every live Codex process for a thread's seat, a shared host included. One that cannot be
/// read is reported as such, never skipped. `None` when the table cannot be read whole.
#[cfg_attr(not(test), expect(dead_code, reason = "the thread seat reads it next"))]
fn thread_processes(
    _pids: Vec<u32>,
    _birth: impl Fn(u32) -> Option<ProcessBirthIdentity>,
    _facts: impl Fn(u32) -> Option<ProcessFacts>,
    _alive: impl Fn(u32) -> bool,
    _directory: impl Fn(u32) -> Option<PathBuf>,
    _uid: impl Fn(u32) -> Option<u32>,
    _own_uid: u32,
) -> Option<Vec<codex_thread_seat::CodexProcess>> {
    None
}

#[cfg(test)]
#[path = "seat_processes/tests.rs"]
mod tests;
