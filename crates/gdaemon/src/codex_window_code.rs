//! The printed code that ties a Codex thread to its pane.
//!
//! A thread on a shared Codex host whose first prompt finds it without a live pane gets a
//! one-time code in the warning line of that prompt's answer. Codex prints the line in the
//! window that shows the thread. The daemon owns that window's pane, reads the screens of its
//! live panes once the answer has gone out, and binds the one pane that shows the code.
//!
//! Codes and counts live in this process's memory only. A code never reaches a record, a
//! receipt, a log or an error text, and neither does the text of a screen.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AnswerNotice, LiveNotice};
use gobby_ingress::sessions::seat_search::Seat;
use rand::{RngCore, rngs::OsRng};
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

use crate::native_seat_repair::{NativeSeatRepair, Refusal, RepairOutcome, WindowClaim};
use crate::run_terminal::RunHost;
use crate::wake_host::TurnProbe;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod install;
pub(crate) mod search;

#[cfg(test)]
#[path = "codex_window_code/tests.rs"]
mod tests;

/// How long a session's last hook is remembered: longer than the longest configurable code.
const HOOK_MEMORY: Duration = Duration::from_secs(600);

/// The configured limits of one code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLimits {
    /// How long a code may bind after it was made.
    pub lifetime: Duration,
    /// How long the panes are searched after the answer went out. Codex shows the line only once
    /// every hook of the prompt has ended. A code found after its lifetime binds nothing.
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
            search: Duration::from_secs(8),
            failed_proofs: 3,
            panes_at_once: 4,
            screen_lines: 400,
        }
    }
}

impl WindowLimits {
    /// The limits in `values`, or the key whose value is out of range.
    pub fn read(values: &Map<String, Value>) -> Result<Self, &'static str> {
        let default = Self::default();
        let seconds = |key: &'static str, default| match values.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_f64()
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .filter(|seconds| !seconds.is_zero())
                .ok_or(key),
        };
        let count = |key: &'static str, default: u32| match values.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .and_then(|count| u32::try_from(count).ok())
                .filter(|count| *count > 0)
                .ok_or(key),
        };
        let size = |key, default: usize| match count(key, 0) {
            Ok(0) => Ok(default),
            read => read.map(|count| count as usize),
        };
        Ok(Self {
            lifetime: seconds("hooks.codex_window_code_lifetime_seconds", default.lifetime)?,
            search: seconds("hooks.codex_window_search_seconds", default.search)?,
            failed_proofs: count("hooks.codex_window_failed_proofs", default.failed_proofs)?,
            panes_at_once: size("hooks.codex_window_panes_at_once", default.panes_at_once)?,
            screen_lines: size("hooks.codex_window_screen_lines", default.screen_lines)?,
        })
    }
}

/// Whom a code was made for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeOwner {
    pub thread: String,
    pub session: Uuid,
    /// The shared host the thread runs on.
    pub host_pid: u32,
    /// When the CLI raised the prompt that the code answers.
    pub submitted_at: DateTime<Utc>,
}

/// One code, as it was printed.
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

impl fmt::Debug for IssuedCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IssuedCode")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// The live codes, each thread's failed proofs in a row, and when each session's last hook came.
#[derive(Default)]
pub struct WindowCodes {
    threads: Mutex<HashMap<String, ThreadCodes>>,
    hooks: Mutex<HashMap<Uuid, Instant>>,
}

#[derive(Default)]
struct ThreadCodes {
    /// The text of the newest code while it is unspent.
    newest: Option<String>,
    failed: u32,
}

impl WindowCodes {
    /// A new code for `owner`, replacing the thread's earlier one. `None` once its proofs
    /// failed too often in a row.
    pub fn issue(&self, owner: CodeOwner, limits: &WindowLimits) -> Option<Arc<IssuedCode>> {
        let mut threads = locked(&self.threads);
        let thread = threads.entry(owner.thread.clone()).or_default();
        if thread.failed >= limits.failed_proofs {
            return None;
        }
        let mut random = [0; 16];
        OsRng.fill_bytes(&mut random);
        let text = format!("{:032x}", u128::from_be_bytes(random));
        thread.newest = Some(text.clone());
        let made = Instant::now();
        Some(Arc::new(IssuedCode {
            text,
            owner,
            made,
            ends: made + limits.lifetime,
        }))
    }

    /// Spends `code`. False when it is spent, replaced or past its lifetime.
    pub fn spend(&self, code: &IssuedCode) -> bool {
        Instant::now() < code.ends
            && locked(&self.threads)
                .get_mut(&code.owner.thread)
                .and_then(|thread| thread.newest.take_if(|newest| *newest == code.text))
                .is_some()
    }

    /// Ends every code that is open now.
    pub fn void_open(&self) {
        for thread in locked(&self.threads).values_mut() {
            thread.newest = None;
        }
    }

    /// Notes that a hook of `session` arrived.
    pub fn hook_arrived(&self, session: Uuid) {
        let mut hooks = locked(&self.hooks);
        hooks.retain(|_, arrived| arrived.elapsed() < HOOK_MEMORY);
        hooks.insert(session, Instant::now());
    }

    /// Whether a hook of `session` arrived at or after `made`.
    pub fn hook_since(&self, session: Uuid, made: Instant) -> bool {
        locked(&self.hooks)
            .get(&session)
            .is_some_and(|arrived| *arrived >= made)
    }

    /// The thread starts again: its failures no longer count.
    pub fn thread_started(&self, thread: &str) {
        self.count(thread, |_| 0);
    }

    /// Failed proofs of `thread` in a row.
    pub fn failures(&self, thread: &str) -> u32 {
        locked(&self.threads)
            .get(thread)
            .map_or(0, |thread| thread.failed)
    }

    fn count(&self, thread: &str, change: impl FnOnce(u32) -> u32) {
        if let Some(thread) = locked(&self.threads).get_mut(thread) {
            thread.failed = change(thread.failed);
        }
    }
}

fn locked<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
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
    /// The hub failed; its own error is logged.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Bound(Uuid),
    Refused(LinkRefusal),
}

/// Settles the submit of the prompt that a code answered. The pane was unknown at the submit, so
/// the composer ledger could not record it then.
pub trait LinkedSubmit: Send + Sync {
    /// `owner`'s prompt was entered in `terminal`, which its code has just linked. Nothing changes
    /// once the session holds another terminal.
    fn settle<'a>(&'a self, owner: &'a CodeOwner, terminal: Uuid) -> BoxFut<'a, ()>;
}

/// Prints codes and binds the panes that show them.
pub struct WindowLinker {
    pub codes: WindowCodes,
    repair: NativeSeatRepair,
    host: Arc<dyn RunHost>,
    windows: Arc<dyn HostWindows>,
    turn: Arc<dyn TurnProbe>,
    /// Present only for the daemon that owns the native composer ledger.
    submit: Option<Arc<dyn LinkedSubmit>>,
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
            repair,
            host,
            windows,
            turn,
            submit: None,
        }
    }

    /// Settles the linked prompt through `submit`.
    pub fn with_linked_submit(self, submit: Arc<dyn LinkedSubmit>) -> Self {
        Self {
            submit: Some(submit),
            ..self
        }
    }

    #[doc(hidden)]
    #[cfg(any(test, feature = "memory-recovery-fixture"))]
    pub fn settles_submits(&self) -> bool {
        self.submit.is_some()
    }

    /// The line for the answer of `owner`'s prompt. The search starts once that answer is sent.
    pub fn notice(
        self: &Arc<Self>,
        owner: CodeOwner,
        limits: WindowLimits,
    ) -> Option<AnswerNotice> {
        let code = self.codes.issue(owner, &limits)?;
        Some(AnswerNotice(Arc::new(PrintedCode {
            linker: Arc::clone(self),
            code,
            limits,
        })))
    }

    /// Finds the pane that shows `code` and binds it to the code's session. Every refusal but
    /// one for a busy holder counts as a failed proof.
    pub async fn link(&self, code: &IssuedCode, limits: &WindowLimits) -> LinkOutcome {
        let session = code.owner.session;
        match self.prove(code, limits).await {
            Ok(terminal) => {
                self.codes.count(&code.owner.thread, |_| 0);
                tracing::info!(
                    target: "gobby.daemon",
                    %session,
                    %terminal,
                    "A printed code linked a Codex thread to its pane"
                );
                // `prove` has committed the link, which the settlement reads and locks.
                if let Some(submit) = &self.submit {
                    submit.settle(&code.owner, terminal).await;
                }
                LinkOutcome::Bound(terminal)
            }
            Err(refusal) => {
                if refusal != LinkRefusal::Bind(Refusal::HolderBusy) {
                    self.codes.count(&code.owner.thread, |failed| failed + 1);
                }
                tracing::info!(
                    target: "gobby.daemon",
                    %session,
                    ?refusal,
                    "A printed code linked no pane"
                );
                LinkOutcome::Refused(refusal)
            }
        }
    }

    async fn prove(&self, code: &IssuedCode, limits: &WindowLimits) -> Result<Uuid, LinkRefusal> {
        let searched_under = self.repair.capture_lease();
        let pane = search::find(self.host.as_ref(), code.text(), limits).await?;
        let windows = self.windows.windows(code.owner.host_pid).await;
        let claim = WindowClaim {
            codes: &self.codes,
            code,
            pane: &pane,
            windows: &windows.ok_or(LinkRefusal::NotAWindow)?,
            turn: self.turn.as_ref(),
            searched_under,
        };
        match self.repair.bind_window(claim).await {
            Ok(RepairOutcome::Bound { terminal, .. }) => Ok(terminal),
            Ok(RepairOutcome::Refused(Refusal::NoUniqueCandidate)) => Err(LinkRefusal::NotAWindow),
            Ok(RepairOutcome::Refused(refusal)) => Err(LinkRefusal::Bind(refusal)),
            Err(_) => Err(LinkRefusal::Failed),
        }
    }
}

/// The line that carries one code, and the search that follows it.
struct PrintedCode {
    linker: Arc<WindowLinker>,
    code: Arc<IssuedCode>,
    limits: WindowLimits,
}

impl LiveNotice for PrintedCode {
    fn line(&self) -> String {
        format!("Gobby is linking this window: {}", self.code.text())
    }

    /// The search is a task of its own, so no hook waits for it.
    fn sent(&self) {
        let (linker, code, limits) = (
            Arc::clone(&self.linker),
            Arc::clone(&self.code),
            self.limits,
        );
        tokio::spawn(async move { linker.link(&code, &limits).await });
    }
}
