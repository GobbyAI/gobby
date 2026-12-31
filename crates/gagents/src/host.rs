//! Host effects for agent attention and wake delivery.

use std::sync::Arc;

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
    /// The current running spawn that owns both the session and its local terminal.
    pub spawned_run_id: Option<Uuid>,
    /// The daemon's durable wake setting for the pane holding this terminal.
    pub pane_no_wakes: bool,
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
    WipeThenPrompt {
        prompt: &'a str,
        run_id: Uuid,
    },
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
    /// No channel exists for this route, as when no SDK resumer is registered.
    Unavailable,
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

/// A validated answer to an interactive terminal prompt.
#[derive(Debug, PartialEq, Eq)]
pub enum AttentionAnswer {
    Option(i64),
    Text(String),
    Key(AttentionKey),
}

#[derive(Debug, PartialEq, Eq)]
pub enum AttentionKey {
    Enter,
    Escape,
    Tab,
    Up,
    Down,
}

pub enum ResponseTargetError {
    NoTerminal,
    MachineNotFound,
    MachineNotOwned,
    Unavailable,
}

pub enum ResponseWrite {
    Delivered,
    Refused {
        node_code: Option<String>,
    },
    /// The daemon could not admit the write, for example after it lost its lease. Nothing was
    /// typed.
    Unavailable,
    Indeterminate,
}

/// The resolved terminal, held under its write guard with its ownership verified.
pub trait ResponseTerminal: Send + Sync {
    fn is_remote(&self) -> bool;
    /// Capture this local terminal and fingerprint it with the entry's provider detector.
    fn fingerprint(&self) -> BoxFut<'_, Result<String, ResponseTargetError>>;
    /// Submit with attention origin and the supplied action key. Node writes guard the
    /// fingerprint before changing the remote composer.
    fn write<'a>(
        &'a self,
        action_key: &'a str,
        fingerprint: &'a str,
        answer: &'a AttentionAnswer,
    ) -> BoxFut<'a, ResponseWrite>;
    /// Refresh a retired local episode from the guarded terminal.
    fn redetect(&self) -> BoxFut<'_, ()>;
}

/// The daemon's attention host, as serve publishes it in the family context.
pub struct SharedAttentionHost(pub Arc<dyn AttentionHost>);

pub trait AttentionHost: Send + Sync {
    /// Resolve only this entry's session or run terminal. Check ownership against the
    /// verified caller before returning the guarded target or capturing any output.
    fn response_terminal<'a>(
        &'a self,
        _entry: &'a crate::attention::AttentionState,
        _caller: &'a gobby_core::admission::Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        Box::pin(async { Err(ResponseTargetError::Unavailable) })
    }

    /// The wake state, after any reconcile that may idle the session. Called once, before
    /// any terminal lock.
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>>;
    /// The wake state read with no reconcile, probe or write, for reads under a terminal lock.
    fn read_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        self.wake_state(session)
    }
    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>>;
    /// Locks `terminal_id` for a focus replay, only while it is still the pane `withheld`
    /// names: the host's own record of the pane the wake was withheld from. Every write of
    /// the locked terminal keeps that authority. A host that cannot honour the record locks
    /// nothing, so a replay never writes under ordinary authority.
    fn lock_withheld_terminal<'a>(
        &'a self,
        _terminal_id: &'a str,
        _withheld: &'a (dyn std::any::Any + Send + Sync),
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async { None })
    }
    /// Reads only the owning node's current report. Missing or stale reports read as unknown.
    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer>;
    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect>;
    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()>;
}
