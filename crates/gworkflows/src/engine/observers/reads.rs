//! The node-aware read seam the native observers read through. Every external fact an
//! observer consults (the stored session row, the live terminal registry, a provider
//! transcript, the handoff configuration) arrives here, so the observers themselves
//! open no file, socket, subprocess or database.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// A read's outcome: the value, an absent row or file, or a read that failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Read<T> {
    Available(T),
    Missing,
    Unavailable,
}

/// The stored session fields the observers read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionRow {
    pub session_type: String,
    pub chat_mode: Option<String>,
    pub transcript_path: Option<String>,
    pub context_used_tokens: Option<i64>,
    pub context_window: Option<i64>,
}

/// The context handoff configuration section; `None` fields take Python's defaults
/// (observer_context_usage.py:21-29).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextConfig {
    pub warn_tokens: Option<i64>,
    pub block_tokens: Option<i64>,
    pub small_window_tokens: Option<i64>,
    pub small_window_warn_ratio: Option<f64>,
    pub small_window_block_ratio: Option<f64>,
    pub extended_window_tokens: Option<i64>,
    pub extended_warn_tokens: Option<i64>,
    pub extended_block_tokens: Option<i64>,
    pub warn_every_tool_calls: Option<i64>,
}

/// The reads the six native observers make.
///
/// Implementation contract, carried from the Python readers so every implementation draws
/// the same lines:
///
/// - `session` and `terminal_live` take the verified driver session id (ruling S2). The
///   observers never read by `HookEvent.metadata._platform_session_id`, which is unverified
///   event input, though Python reads by it (workflows/hooks.py:302). A database deadline or
///   cancellation is not representable here; Python re-raises it out of the dispatcher
///   (observer_dispatch.py:76-77).
/// - `terminal_live` answers `resolve_live_for_session(session) is not None`
///   (observer_terminal_hosting.py:18-20): `Available(true)` for a live managed target,
///   `Available(false)` or `Missing` for none, `Unavailable` when the registry raised.
/// - `transcript(path, Some(bytes))` is the turn-interrupt tail read
///   (sessions/transcript_interrupt.py:23-40): expand `~`, read the last `bytes` bytes, and
///   when the read started past offset 0 drop everything up to and including the first
///   `\n` (no `\n` at all means an empty text). A blank path or an `OSError` is
///   `Unavailable` or `Missing`; both read as no records.
/// - `transcript(path, None)` is the whole-file read for the Codex collaboration mode
///   (observer_plan_mode.py:276-317). The path is used exactly as stored, with no `~`
///   expansion.
/// - Invalid UTF-8: Python decodes each JSONL line separately and skips a line that does
///   not decode. A reader must keep that property, for example by replacing each
///   undecodable line with an empty line, so one bad line does not hide the others.
pub trait ObserverReads: Send + Sync {
    fn session<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<SessionRow>>;
    fn terminal_live<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<bool>>;
    fn transcript<'a>(&'a self, path: &'a str, tail: Option<u64>) -> BoxFut<'a, Read<String>>;
    fn context_config(&self) -> Option<ContextConfig>;
}
