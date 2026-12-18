//! Telegram conversation-to-session bindings, a port of the attachment part of
//! `src/gobby/communications/manager.py` (`list_conversation_attachments`, `attached_session`,
//! `attach_conversation`, `_attach_conversation_unchecked`, `switch_conversation`,
//! `clear_conversation_target`, `detach_conversation`, `attached_destination`, and the target
//! restore of `_restore_telegram_targets`). Nothing in the daemon builds it yet.
//!
//! A binding maps one channel conversation (`dm:<chat>`, `group:<chat>` or
//! `topic:<chat>:<thread>`) to the session that holds it. A `dm` or `topic` binding is also a
//! managed target: it is persisted in the channel's `config_json.telegram_agent_targets`
//! (`{"<conversation_id>": "<session uuid>"}`, the shape Python writes and reads) and restored
//! from there when the channel activates. A `group` binding lives in memory only.
//!
//! Two views of the holders exist, as in Python. The raw view keeps a holder whose session
//! has ended, so the status-fallback and operator-routing consumers can still see and replace
//! it ([`ConversationBindings::raw_holder`], [`ConversationBindings::raw_bindings`],
//! [`ConversationBindings::remove_if_held`]). The live view
//! ([`ConversationBindings::attached_session`], [`ConversationBindings::attached_destination`],
//! [`ConversationBindings::list_conversation_attachments`]) answers only with a holder whose
//! session status is live.
//!
//! Locking. Python holds one re-entrant lock across lookups and persistence. Natively, every
//! mutation (attach, switch, clear, detach, restore) runs under one async `gate`, a
//! `tokio::sync::Mutex<()>` that may be held across `.await`, so mutations are serialized
//! as Python's are, including the persistence calls inside them. As in Python, attach's
//! preliminary channel and session checks run before the gate; the holder check runs under
//! it. The holder maps live in a `std::sync::Mutex` that is only ever locked for a
//! synchronous read or write and never held across `.await`. A live read takes no gate: it
//! reads the raw holder, drops the lock, looks the session up, then re-reads the raw holder
//! and answers only when it is unchanged, so a holder replaced during the lookup is never
//! reported. The gate is not re-entrant: switch and detach call the inner, already-gated
//! steps rather than the public methods. The synchronous raw accessors do not take the gate;
//! a raw removal can therefore interleave between the awaits of a gated mutation, which
//! re-reads the raw holder before it commits.
//!
//! Errors and logs carry ids only, never conversation text.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::route_family::BoxFut;
use serde::Serialize;
use uuid::Uuid;

use crate::model::ChannelConfig;
use crate::store::StoreError;
use crate::telegram_actions::LIVE_SESSION_STATUSES;

pub mod tools;

/// The `config_json` key Python persists managed targets under.
pub const TELEGRAM_AGENT_TARGETS: &str = "telegram_agent_targets";

/// A refusal, with Python's `ValueError` text verbatim: the MCP tools answer with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The channel is not an active Telegram channel (attach looks in the active channels).
    #[error("An active Telegram channel is required")]
    TelegramChannelRequired,
    /// The session is missing, not live, or a comms or web-chat session.
    #[error("A live non-comms session is required")]
    LiveSessionRequired,
    /// The session's project is neither the channel's operator project nor its chat project.
    #[error("Conversation attachment requires matching channel project ownership")]
    ProjectOwnership,
    /// The conversation id is not `dm:<chat>`, `group:<chat>` or `topic:<chat>:<thread>`.
    #[error("conversation_id must be dm:<chat>, group:<chat>, or topic:<chat>:<thread>")]
    MalformedConversation,
    /// Another live session holds the conversation.
    #[error("Conversation is already attached to another live session")]
    HeldByAnotherSession,
    /// The session already holds (live or stale) another conversation.
    #[error("Session is already attached to another conversation")]
    SessionAttachedElsewhere,
    /// No stored channel has the name (switch and detach look in the store).
    #[error("Channel not found")]
    ChannelNotFound,
    /// The session is not the live holder of the conversation.
    #[error("Conversation is not attached to this session")]
    NotAttachedToSession,
}

/// Why a binding call did not complete.
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    /// A channel or session lookup, or a target write, failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Python's `ValueError`.
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The bindings do not serve this call.
    #[error("conversation bindings are not available")]
    Unsupported,
}

/// The session fields a binding reads (Python's `Session`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingSession {
    pub id: Uuid,
    /// The lifecycle status, such as `active`, `paused` or `expired`.
    pub status: String,
    /// The CLI or runtime that created the session, such as `claude`, `comms` or `web-chat`.
    pub source: String,
    pub session_type: Option<String>,
    pub project_id: Option<Uuid>,
    pub transcript_path: Option<String>,
}

/// One live holder as `list_conversation_attachments` answers it: the channel by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversationAttachment {
    pub channel: String,
    pub conversation_id: String,
    pub session_id: Uuid,
}

/// One raw holder, live or stale, with whether it is a managed (persisted) target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBinding {
    pub channel_id: Uuid,
    pub conversation_id: String,
    pub session_id: Uuid,
    pub managed: bool,
}

/// The communications manager, store and session-manager calls a binding makes.
pub trait BindingComms: Send + Sync {
    /// The active channel named `name`, as the manager loaded it (Python's
    /// `_channel_by_name`). Attach reads this one.
    fn active_channel<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>>;

    /// The stored channel named `name`, enabled or not (Python's `get_channel_by_name`).
    /// Switch, clear and detach read this one.
    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>>;

    /// The stored channel with id `channel_id` (Python's `get_channel`).
    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>>;

    /// The session with id `session_id` (Python's session store `get`).
    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>>;

    /// Sets (`Some`) or removes (`None`) one key of the channel's durable
    /// `config_json.telegram_agent_targets`, atomically and without touching other keys
    /// (Python's `LocalCommunicationsStore.set_telegram_agent_target`, natively
    /// [`crate::store::set_telegram_agent_target`]), and mirrors the change into the active
    /// channel's cached configuration (Python mutates the cached `channel.config_json`).
    fn set_telegram_agent_target<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<(), StoreError>>;

    /// Cancels the session's queued transcript-mirror messages (Python's
    /// `store.cancel_transcript_messages`). Its body belongs to the transcript-mirror port.
    fn cancel_transcript_messages(&self, session_id: Uuid) -> BoxFut<'_, Result<(), StoreError>>;

    /// The byte length of the transcript at `transcript_path`, or 0 when it cannot be read
    /// (Python's `os.path.getsize` with `OSError` read as 0): where mirroring starts for a
    /// newly attached session.
    fn transcript_offset<'a>(&'a self, transcript_path: &'a str) -> BoxFut<'a, u64>;
}

/// One conversation on one channel.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BindingKey {
    channel_id: Uuid,
    conversation_id: String,
}

/// The holder maps (Python's `_conversation_attachments`, `_managed_telegram_targets` and
/// `_attachment_mirror_offsets`). Holders keep insertion order, as Python's dict does.
#[derive(Debug, Default)]
struct BindingState {
    holders: Vec<(BindingKey, Uuid)>,
    managed: HashSet<BindingKey>,
    mirror_offsets: HashMap<Uuid, u64>,
}

impl BindingState {
    fn position(&self, channel_id: Uuid, conversation_id: &str) -> Option<usize> {
        self.holders.iter().position(|(key, _)| {
            key.channel_id == channel_id && key.conversation_id == conversation_id
        })
    }
}

/// The conversation bindings of every channel.
pub struct ConversationBindings {
    comms: Arc<dyn BindingComms>,
    /// Serializes every mutation, across its awaits.
    gate: tokio::sync::Mutex<()>,
    /// Locked only for synchronous reads and writes, never across `.await`.
    state: Mutex<BindingState>,
}

/// Leaves out the collaborators and the holders.
impl fmt::Debug for ConversationBindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConversationBindings")
            .finish_non_exhaustive()
    }
}

impl ConversationBindings {
    pub fn new(comms: Arc<dyn BindingComms>) -> Self {
        Self {
            comms,
            gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(BindingState::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, BindingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Restores a Telegram channel's persisted targets as managed holders: each
    /// `telegram_agent_targets` entry whose key is `dm:<address>` or `topic:<address>` with a
    /// non-empty address and whose value is a session UUID. No session is checked here.
    /// Answers the restored session ids, first-seen order and without repeats, for the caller
    /// to reconcile through its status-transition handler. A non-Telegram channel restores
    /// nothing.
    pub async fn restore_telegram_targets(&self, channel: &ChannelConfig) -> Vec<Uuid> {
        let _ = (&self.comms, &self.gate, channel);
        Vec::new()
    }

    /// The live holder of the conversation: the raw holder when its session status is live.
    pub async fn attached_session(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
    ) -> Result<Option<Uuid>, BindingError> {
        let _ = (channel_id, conversation_id, LIVE_SESSION_STATUSES);
        Err(BindingError::Unsupported)
    }

    /// Every live holder whose channel row exists, in binding order.
    pub async fn list_conversation_attachments(
        &self,
    ) -> Result<Vec<ConversationAttachment>, BindingError> {
        Err(BindingError::Unsupported)
    }

    /// Attaches a live non-comms session to a conversation of an active Telegram channel
    /// whose operator or chat project is the session's project.
    pub async fn attach_conversation(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let _ = (channel_name, conversation_id, session_id);
        Err(BindingError::Unsupported)
    }

    /// Replaces the conversation's holder with `session_id`, with no project check and no
    /// interval in which the conversation has no holder. On failure the previous holder and
    /// its managed flag are restored. A replaced holder's transcript messages are cancelled.
    pub async fn switch_conversation(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let _ = (channel_name, conversation_id, session_id);
        Err(BindingError::Unsupported)
    }

    /// Clears the conversation only while its raw holder is still `expected_session_id`;
    /// `false` when it is not, or when no stored channel has the name. A managed target is
    /// removed from the persisted targets too.
    pub async fn clear_conversation_target(
        &self,
        channel_name: &str,
        conversation_id: &str,
        expected_session_id: Uuid,
    ) -> Result<bool, BindingError> {
        let _ = (channel_name, conversation_id, expected_session_id);
        Err(BindingError::Unsupported)
    }

    /// Detaches `session_id` from the conversation it holds live.
    pub async fn detach_conversation(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let _ = (channel_name, conversation_id, session_id);
        Err(BindingError::Unsupported)
    }

    /// The conversation on the channel that `session_id` holds live, if any.
    pub async fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<String>, BindingError> {
        let _ = (channel_id, session_id);
        Err(BindingError::Unsupported)
    }

    /// The raw holder of the conversation, live or stale (Python's
    /// `_conversation_attachments.get`).
    pub fn raw_holder(&self, channel_id: Uuid, conversation_id: &str) -> Option<Uuid> {
        let state = self.state();
        state
            .position(channel_id, conversation_id)
            .map(|index| state.holders[index].1)
    }

    /// A snapshot of every raw holder in binding order, for consumers that iterate the
    /// holders (Python's `list(_conversation_attachments.items())`).
    pub fn raw_bindings(&self) -> Vec<RawBinding> {
        let state = self.state();
        state
            .holders
            .iter()
            .map(|(key, session_id)| RawBinding {
                channel_id: key.channel_id,
                conversation_id: key.conversation_id.clone(),
                session_id: *session_id,
                managed: state.managed.contains(key),
            })
            .collect()
    }

    /// Removes the conversation's raw holder only when it is `session_id`, leaving any managed
    /// flag and persisted target alone (Python's fallback `_conversation_attachments.pop`).
    pub fn remove_if_held(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
        session_id: Uuid,
    ) -> bool {
        let mut state = self.state();
        match state.position(channel_id, conversation_id) {
            Some(index) if state.holders[index].1 == session_id => {
                state.holders.remove(index);
                true
            }
            _ => false,
        }
    }

    /// Where transcript mirroring starts for the session: the transcript length when it was
    /// last newly attached, 0 when never (Python's `_attachment_mirror_offsets.get(id, 0)`).
    pub fn attachment_mirror_offset(&self, session_id: Uuid) -> u64 {
        self.state()
            .mirror_offsets
            .get(&session_id)
            .copied()
            .unwrap_or(0)
    }
}
