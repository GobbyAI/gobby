//! Which Codex TUI a shared host's thread belongs to.
//!
//! The hooks of every thread on a shared host are children of one worker, so the process tree
//! names no TUI. The daemon's own records and the kernel's process table decide instead: the TUI
//! the thread's row records, the one TUI whose command line resumes the thread, or the TUI whose
//! `/clear` started it. Anything unread, ambiguous or owned elsewhere proves no seat.

use std::path::PathBuf;

use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::seat_search::{Seat, SeatOwner};

/// What the thread's hook is, as far as the choice of a seat depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatHook {
    /// A SessionStart from anything but `/clear`.
    Start,
    /// A SessionStart from `/clear`.
    Clear,
    Prompt,
    /// Any other hook. It reads the recorded TUI and never scans the process table.
    Other,
}

/// The seat decision of one hook.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ThreadSeat {
    Proven(Seat),
    Unproven,
    /// A prompt's thread is named by a TUI other than the one its row records.
    Mismatch,
}

/// One live process named `codex`, a shared host included.
#[derive(Clone, Debug)]
pub struct CodexProcess {
    pub seat: Seat,
    /// `None` when the live process cannot be read.
    pub argv: Option<Vec<String>>,
    pub cwd: PathBuf,
    pub codex_parent: bool,
    /// Whether it runs as the daemon's own user, or `None` when its user cannot be read.
    pub own_user: Option<bool>,
}

/// One admitted hook of a thread on the shared host `host_pid`.
#[derive(Clone, Copy, Debug)]
pub struct ThreadSeatRequest<'a> {
    pub thread_id: &'a str,
    pub hook: SeatHook,
    pub host_pid: u32,
    /// The TUI the thread's own row records.
    pub recorded: Option<Seat>,
}

/// The facts a decision reads, each from the kernel or the hub.
pub trait ThreadSeatFacts: Sync {
    /// Whether the process with this pid and birth still runs.
    fn is_live(&self, seat: Seat) -> bool;

    /// Every live `codex` process, or `None` when the table cannot be read whole.
    fn processes(&self) -> BoxFut<'_, Option<Vec<CodexProcess>>>;

    /// Who else records this TUI: any Codex row but the thread's own, whatever its status.
    fn other_owner<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>>;

    /// Whether the clear proof names this TUI as the thread's seat.
    fn proves_clear<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;
}

/// Decides the seat of one hook's thread.
pub async fn resolve(
    _request: ThreadSeatRequest<'_>,
    _facts: &dyn ThreadSeatFacts,
) -> Result<ThreadSeat, DispatchError> {
    Ok(ThreadSeat::Unproven)
}

#[cfg(test)]
#[path = "codex_thread_seat/tests.rs"]
mod tests;
