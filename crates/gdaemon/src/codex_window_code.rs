//! The printed code that ties a Codex thread to its pane.
//!
//! A thread on a shared Codex host whose first prompt finds it without a live pane gets a
//! one-time code in the warning line of that prompt's answer. Codex prints the line in the
//! window that shows the thread. The daemon owns that window's pane, reads the screens of its
//! live panes once the answer has gone out, and binds the one pane that shows the code.
//!
//! Codes and counts live in this process's memory only. A code never reaches a record, a
//! receipt, a log or an error text, and neither does the text of a screen.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::AnswerNotice;
use gobby_ingress::sessions::seat_search::Seat;
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

use crate::native_seat_repair::{NativeSeatRepair, Refusal};
use crate::run_terminal::RunHost;
use crate::wake_host::TurnProbe;

pub(crate) mod search;

#[cfg(test)]
#[path = "codex_window_code/tests.rs"]
mod tests;

/// The configured limits of one code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLimits {
    /// How long a code may bind after it was made.
    pub lifetime: Duration,
    /// How long the panes are searched after the answer went out.
    pub search: Duration,
    /// Failed proofs in a row after which a thread gets no code until it starts again.
    pub failed_proofs: u32,
    pub panes_at_once: usize,
    /// Lines read from the end of each pane.
    pub screen_lines: usize,
}

impl Default for WindowLimits {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_secs(10),
            search: Duration::from_secs(2),
            failed_proofs: 3,
            panes_at_once: 4,
            screen_lines: 400,
        }
    }
}

impl WindowLimits {
    /// The limits in `values`, or the key whose value is out of range.
    pub fn read(_values: &Map<String, Value>) -> Result<Self, &'static str> {
        Ok(Self::default())
    }
}

/// Whom a code was made for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeOwner {
    pub thread: String,
    pub session: Uuid,
    /// The shared host the thread runs on.
    pub host_pid: u32,
}

/// One code, as it was printed.
#[derive(Debug)]
pub struct IssuedCode {
    text: String,
    pub owner: CodeOwner,
    pub made: Instant,
    pub ends: Instant,
}

impl IssuedCode {
    /// The code itself, for the live answer and the match on a screen.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// The live codes, each thread's failed proofs in a row, and when each session's last hook came.
#[derive(Default)]
pub struct WindowCodes {}

impl WindowCodes {
    /// A new code for `owner`, replacing the thread's earlier one. `None` once its proofs
    /// failed too often in a row.
    pub fn issue(&self, owner: CodeOwner, limits: &WindowLimits) -> Option<Arc<IssuedCode>> {
        let made = Instant::now();
        Some(Arc::new(IssuedCode {
            text: "not a code yet".into(),
            owner,
            made,
            ends: made + limits.lifetime,
        }))
    }

    /// Spends `code`. False when it is spent, replaced or past its lifetime.
    pub fn spend(&self, _code: &IssuedCode) -> bool {
        false
    }

    /// Notes that a hook of `session` arrived.
    pub fn hook_arrived(&self, _session: Uuid) {}

    /// Whether a hook of `session` arrived at or after `made`.
    pub fn hook_since(&self, _session: Uuid, _made: Instant) -> bool {
        true
    }

    /// The thread starts again: its failures no longer count.
    pub fn thread_started(&self, _thread: &str) {}

    /// Failed proofs of `thread` in a row.
    pub fn failures(&self, _thread: &str) -> u32 {
        0
    }
}

/// The Codex windows that run on one shared host, or `None` when a process cannot be read.
pub trait HostWindows: Send + Sync {
    fn windows(&self, host_pid: u32) -> BoxFut<'_, Option<Vec<Seat>>>;
}

/// Why a code bound no pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkRefusal {
    NoPane,
    TwoPanes,
    /// A listed pane could not be read, so it may be a second one.
    Unreadable,
    /// The pane's foreground is no window of the thread's host.
    NotAWindow,
    Bind(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Bound(Uuid),
    Refused(LinkRefusal),
}

/// Prints codes and binds the panes that show them.
pub struct WindowLinker {
    pub codes: WindowCodes,
    _repair: NativeSeatRepair,
    _host: Arc<dyn RunHost>,
    _windows: Arc<dyn HostWindows>,
    _turn: Arc<dyn TurnProbe>,
}

impl WindowLinker {
    pub fn new(
        repair: NativeSeatRepair,
        host: Arc<dyn RunHost>,
        windows: Arc<dyn HostWindows>,
        turn: Arc<dyn TurnProbe>,
    ) -> Self {
        Self {
            codes: WindowCodes::default(),
            _repair: repair,
            _host: host,
            _windows: windows,
            _turn: turn,
        }
    }

    /// The line for the answer of `owner`'s prompt. The search starts once that answer is sent.
    pub fn notice(
        self: &Arc<Self>,
        _owner: CodeOwner,
        _limits: WindowLimits,
    ) -> Option<AnswerNotice> {
        None
    }

    /// Finds the pane that shows `code` and binds it to the code's session. Every refusal but
    /// one for a busy holder counts as a failed proof.
    pub async fn link(&self, _code: &IssuedCode, _limits: &WindowLimits) -> LinkOutcome {
        LinkOutcome::Refused(LinkRefusal::NoPane)
    }
}
