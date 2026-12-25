//! The Codex processes a `/clear` may name as its seat, read from the kernel alone.
//!
//! Python scans every `codex` process and keeps the seat TUIs (terminal_context.py:548-568
//! and :592-604). It skips a process it cannot inspect; here a live one that could be in the
//! searched directory refuses the whole capture, because a hidden second seat would make a
//! guess look like a sole candidate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::process_identity::table::{
    self, ProcessFacts, is_alive, process_facts, process_ids,
};
use gobby_core::process_identity::{ProcessBirthIdentity, process_birth_identity};
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::seat_search::{Seat, SeatProcess};
use tokio::sync::OnceCell;

use crate::codex_thread_seat::{self, host_windows};
use crate::codex_window_code::HostWindows;
use crate::front_door::peer_identity::{ProcessTable, SystemTable};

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

/// The one look at the process table a delivery's `/clear` takes. The claim and the start lane
/// share it, so what one proves the other cannot miss.
#[derive(Clone, Default)]
pub struct ClearScan(Arc<OnceCell<Option<SeatCapture>>>);

impl ClearScan {
    /// Whoever asks first takes the capture. `None` means it is void and proves nothing. Both
    /// must pass the hook's own `cwd`: the first one fixes the directory for the other.
    pub(super) async fn capture(&self, cwd: &Path) -> Option<&SeatCapture> {
        let capture = self.0.get_or_init(|| SeatCapture::take(cwd));
        capture.await.as_ref()
    }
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
    async fn take(cwd: &Path) -> Option<Self> {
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
            .inspect_err(|reason| {
                tracing::warn!(
                    reason,
                    "A clear ends no session: its process capture is void"
                );
            })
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
fn thread_processes(
    pids: Vec<u32>,
    birth: impl Fn(u32) -> Option<ProcessBirthIdentity>,
    facts: impl Fn(u32) -> Option<ProcessFacts>,
    alive: impl Fn(u32) -> bool,
    directory: impl Fn(u32) -> Option<PathBuf>,
    uid: impl Fn(u32) -> Option<u32>,
    own_uid: u32,
) -> Option<Vec<codex_thread_seat::CodexProcess>> {
    let mut found = Vec::new();
    for pid in pids {
        let Some(first) = birth(pid).filter(|birth| birth.name == CODEX) else {
            continue;
        };
        let facts = facts(pid);
        let own_user = uid(pid).map(|uid| uid == own_uid);
        if (facts.is_none() || own_user.is_none()) && !alive(pid) {
            continue;
        }
        if facts.as_ref().is_some_and(|facts| facts.birth != first) {
            return None;
        }
        let codex_parent = facts.as_ref().and_then(|facts| {
            if facts.parent_pid <= INIT {
                return Some(false);
            }
            // Born later than its child, it is a reuse of the parent's pid.
            birth(facts.parent_pid)
                .filter(|parent| parent.created_at <= first.created_at)
                .map(|parent| parent.name == CODEX)
        });
        let seat = Seat {
            pid,
            create_time: first.created_at,
        };
        found.push(match (facts, codex_parent) {
            (Some(facts), Some(codex_parent)) => codex_thread_seat::CodexProcess {
                seat,
                argv: Some(facts.argv),
                cwd: facts.cwd,
                codex_parent,
                own_user,
            },
            // With no known parent it may be a TUI or a helper, so it counts as unread.
            (facts, _) => codex_thread_seat::CodexProcess {
                seat,
                argv: None,
                cwd: facts
                    .map(|facts| facts.cwd)
                    .or_else(|| directory(pid))
                    .unwrap_or_default(),
                codex_parent: false,
                own_user,
            },
        });
    }
    Some(found)
}

/// [`thread_processes`] over the kernel's process table.
pub(super) async fn live_thread_processes() -> Option<Vec<codex_thread_seat::CodexProcess>> {
    tokio::task::spawn_blocking(|| {
        thread_processes(
            process_ids()?,
            process_birth_identity,
            process_facts,
            is_alive,
            table::cwd,
            |pid| SystemTable.real_uid(pid),
            SystemTable.own_uid(),
        )
    })
    .await
    .ok()
    .flatten()
}

/// The windows of a shared host, read from the kernel's process table.
pub struct LiveWindows;

impl HostWindows for LiveWindows {
    fn windows(&self, host_pid: u32) -> BoxFut<'_, Option<Vec<Seat>>> {
        Box::pin(async move { host_windows(&live_thread_processes().await?, host_pid) })
    }
}

#[cfg(test)]
#[path = "seat_processes/tests.rs"]
mod tests;
