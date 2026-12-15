//! Host effects for agent attention and wake delivery.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WakeRoute {
    LocalTerminal(String),
    NodeTerminal { id: String, machine_id: String },
    WebChat,
    Sdk,
    Unavailable,
}

#[derive(Clone, Debug)]
pub struct WakeState {
    pub status: String,
    pub route: WakeRoute,
    pub unread: bool,
    pub debounced: bool,
    pub handoff_pending: bool,
    /// Identity of the current compact attempt with a confirmed boundary and authorized continuation.
    /// Read from daemon-owned handoff state together with the session's current route and status.
    pub handoff_attempt: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComposerState {
    Empty,
    Draft,
    Held { text: String, unsubmitted: bool },
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposerActivity {
    pub state: ComposerState,
    pub blocked_reason: Option<String>,
    pub open_turn_fingerprint: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum NodeComposer {
    Empty,
    Draft,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub enum ForegroundProcess {
    AgentCli,
    BareShell,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeWrite<'a> {
    Prompt(&'a str),
    /// Submits the exact canonical wake already stranded in the composer.
    EnterOnly,
}

/// The authorization acquired under the composer lock for one terminal write.
pub struct GuardedWake<'a> {
    pub(crate) session: Uuid,
    pub(crate) state: &'a WakeState,
    pub(crate) activity: &'a ComposerActivity,
    pub(crate) require_unread: bool,
    pub(crate) effect: WakeWrite<'a>,
}

#[derive(Clone, Copy, Debug)]
pub enum WakeEffect {
    Delivered(DateTime<Utc>),
    Refused(&'static str),
    Failed(&'static str),
    Indeterminate,
}

/// The holder of the shared composer lock for a local terminal.
/// Dropping the handle releases the lock. Each probe and write uses the same terminal binding.
pub trait WakeTerminal: Send {
    /// Combines the composer ledger with current transcript activity. Probe failures return unknown.
    fn activity(&mut self, session: Uuid) -> BoxFut<'_, ComposerActivity>;
    /// Updates the composer attention item from an observed ledger state or a reported block.
    fn sync_composer_attention<'a>(
        &'a mut self,
        session: Uuid,
        blocked_reason: Option<&'a str>,
    ) -> BoxFut<'a, ()>;
    /// Checks focus and remembers the session for a require-unread wake when focus is released.
    fn hold_if_focused(&mut self, session: Uuid) -> BoxFut<'_, bool>;
    fn foreground(&mut self) -> BoxFut<'_, ForegroundProcess>;
    /// Calls `GuardedWake::revalidate` with current host facts at the dispatch boundary and
    /// verifies the pane remains unfocused with an agent CLI in the foreground.
    /// Submits without clearing composer text. If a partial write may have reached the terminal,
    /// the host preserves the composer ledger and reports indeterminate.
    fn write<'a>(&'a mut self, request: GuardedWake<'a>) -> BoxFut<'a, WakeEffect>;
}

pub trait AttentionHost: Send + Sync {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>>;
    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>>;
    /// Reads only the owning node's current report. Missing or stale reports read as unknown.
    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer>;
    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect>;
    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()>;
}
