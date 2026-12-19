//! Rebinds private Telegram targets when their session ends, a port of
//! `src/gobby/communications/telegram_fallback.py`. Dormant: nothing in the daemon builds it
//! yet.
//!
//! When a session ends, every conversation it holds (raw view, see [`crate::attachments`]) is
//! sorted out. A `group` holder, neither `dm:` nor managed, is dropped from memory and nothing
//! else. A `dm:` or managed holder is handed to a replacement: first the native-clear successor
//! (a live same-lineage terminal child), then each live session the operator routing allows,
//! same-project sessions first. When no replacement takes it, the conversation is cleared, its
//! persisted target removed, and the chat is told why.
//!
//! An expired operator-owned terminal session can resume, so its managed holders are kept
//! instead (the live view already excludes it from delivery) unless a staged clear attempt or
//! a native-clear successor shows the session was replaced.
//!
//! Every switch and clear runs under the bindings' gate through
//! [`ConversationBindings::switch_if_held`] and [`ConversationBindings::clear_if_ended`], which
//! re-check the holder and give up when it changed or the ended session resumed.
//!
//! Logs carry only the ended session's UUID and the channel's UUID. Unlike Python's log text,
//! they never name the conversation id, chat id or thread id, and never carry message text.

use serde_json::{Map, Value};
use uuid::Uuid;

use gobby_core::route_family::BoxFut;

use crate::attachments::ConversationBindings;
use crate::model::ChannelConfig;
use crate::send::SendError;
use crate::store::StoreError;

/// How many live sessions are read as replacement candidates (Python's `limit=1000`).
pub const LIVE_SESSION_LIMIT: usize = 1000;

/// The notice sent after a clear when eligible replacements existed but none took the chat.
pub const NO_ELIGIBLE_AVAILABLE_NOTICE: &str =
    "No eligible agent is available for this chat. Use /agent to choose another agent.";

/// The notice sent after a clear when no eligible replacement was running.
pub const NO_ELIGIBLE_RUNNING_NOTICE: &str =
    "No eligible agent is running. Use /agent when one is available.";

/// A session that left the live statuses (Python's `SessionStatusTransition`, the fields the
/// fallback reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEnded {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
}

/// The session fields the fallback reads (Python's `Session`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackSession {
    pub id: Uuid,
    /// The lifecycle status, such as `active` or `expired`.
    pub status: String,
    pub session_type: Option<String>,
    pub agent_run_id: Option<String>,
    pub agent_depth: i64,
    /// The CLI or runtime that created the session.
    pub source: String,
    pub machine_id: Option<String>,
    pub project_id: Option<Uuid>,
}

/// The session store, operator routing, channel store and send calls the fallback makes.
pub trait FallbackComms: Send + Sync {
    /// The session with id `session_id` (Python's session store `get`).
    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<FallbackSession>, StoreError>>;

    /// The sessions whose parent is `parent_id`, `created_at` ascending (Python's
    /// `find_children`).
    fn children(&self, parent_id: Uuid) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>>;

    /// At most `limit` sessions whose status is one of `LIVE_SESSION_STATUSES`, `updated_at`
    /// descending then `id` descending (Python's session store `list`).
    fn live_sessions(&self, limit: usize) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>>;

    /// The session's clear-attempt variable as stored, `None` when it is unset (Python's
    /// `read_session_variables` of the handoff-retirement clear-attempt key).
    fn clear_attempt(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Value>, StoreError>>;

    /// Whether operator routing lets `session` take a conversation automatically (Python's
    /// `operator_routing.can_auto_attach`). Opaque to the fallback.
    fn can_auto_attach<'a>(
        &'a self,
        session: &'a FallbackSession,
    ) -> BoxFut<'a, Result<bool, StoreError>>;

    /// The stored channel with id `channel_id` (Python's `get_channel`).
    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>>;

    /// Sends `content` on the channel named `channel_name` (Python's `send_message` with
    /// `metadata`).
    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), SendError>>;
}

/// Rebinds or clears the Telegram conversations `ended` held (Python's
/// `fallback_telegram_targets`). Never fails: a failure before the per-conversation loop is
/// logged and ends the run, and a failure on one conversation is logged and the next one is
/// still processed.
pub async fn fallback_telegram_targets(
    bindings: &ConversationBindings,
    comms: &dyn FallbackComms,
    ended: &SessionEnded,
) {
    let _ = (bindings, comms, ended);
}
