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
//! Read path. Restore installs persisted holders without looking their sessions up, so a
//! restored holder may name an ended, deleted or web-chat session until the caller's status
//! reconcile replaces it. That is safe because every routing read goes through the live view:
//! `attached_session`, `attached_destination` and `list_conversation_attachments` each look
//! the raw holder's session up and answer it only while its status is live. Only the raw
//! accessors, whose consumers exist to replace such holders, see a restored holder unchecked.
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
//! steps rather than the public methods. The synchronous raw accessors do not take the gate.
//! The one ungated writer, `remove_if_held`, refuses every `dm:` and managed key, checking and
//! removing under one lock acquisition, so it never touches a key the gated fallback switch
//! handles; on a `group` key it can still interleave between the awaits of a gated mutation,
//! which re-reads the raw holder before it commits.
//!
//! Errors and logs carry ids only, never conversation text.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::route_family::BoxFut;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::model::ChannelConfig;
use crate::store::StoreError;
use crate::telegram_actions::LIVE_SESSION_STATUSES;

pub mod tools;

/// The `config_json` key Python persists managed targets under.
pub const TELEGRAM_AGENT_TARGETS: &str = "telegram_agent_targets";

/// The only channel type that takes bindings.
const TELEGRAM: &str = "telegram";

/// Session sources that may never hold a conversation (Python's
/// `session.source in {"comms", "web-chat", "web_chat"}`).
const UNATTACHABLE_SOURCES: [&str; 3] = ["comms", "web-chat", "web_chat"];

/// The session type that may never hold a conversation.
const WEB_CHAT_SESSION_TYPE: &str = "web_chat";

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

impl BindingKey {
    fn new(channel_id: Uuid, conversation_id: &str) -> Self {
        Self {
            channel_id,
            conversation_id: conversation_id.to_owned(),
        }
    }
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

    fn holder(&self, key: &BindingKey) -> Option<Uuid> {
        self.position(key.channel_id, &key.conversation_id)
            .map(|index| self.holders[index].1)
    }

    /// Python's `_conversation_attachments[key] = session_id`: an existing key keeps its
    /// place, a new one goes last.
    fn set_holder(&mut self, key: BindingKey, session_id: Uuid) {
        match self.position(key.channel_id, &key.conversation_id) {
            Some(index) => self.holders[index].1 = session_id,
            None => self.holders.push((key, session_id)),
        }
    }

    /// Python's `_conversation_attachments.pop(key, None)`.
    fn remove(&mut self, key: &BindingKey) -> Option<Uuid> {
        self.position(key.channel_id, &key.conversation_id)
            .map(|index| self.holders.remove(index).1)
    }

    /// Removes the conversation's holder only when it is `session_id`; whether it did.
    fn remove_if_holder(
        &mut self,
        channel_id: Uuid,
        conversation_id: &str,
        session_id: Uuid,
    ) -> bool {
        match self.position(channel_id, conversation_id) {
            Some(index) if self.holders[index].1 == session_id => {
                self.holders.remove(index);
                true
            }
            _ => false,
        }
    }

    /// Whether `session_id` holds, live or stale, a conversation other than `key`.
    fn holds_elsewhere(&self, key: &BindingKey, session_id: Uuid) -> bool {
        self.holders
            .iter()
            .any(|(bound, holder)| *holder == session_id && bound != key)
    }
}

/// What a checked claim commits under the gate.
struct Claim {
    key: BindingKey,
    session_id: Uuid,
    /// A `dm` or `topic` target, persisted; a `group` one is not.
    managed: bool,
    /// The transcript length, read before the gate; recorded only for a new holder.
    offset: u64,
    /// A switch: Python pops the holder first, so its commit skips the live-holder check,
    /// always records the offset and cancels the new holder's queue, and re-inserts the key
    /// last. Natively the holder is never popped; the commit replaces it in one step instead.
    switching: bool,
}

/// Whether `conversation_id` is well formed, and if so whether it is a managed (`dm` or
/// `topic`) target: Python's `partition(":")` then `split(":")` check.
fn managed_kind(conversation_id: &str) -> Result<bool, Refusal> {
    let (kind, parts) = conversation_id
        .split_once(':')
        .unwrap_or((conversation_id, ""));
    let components: Vec<&str> = parts.split(':').collect();
    let count_ok = match kind {
        "dm" | "group" => components.len() == 1,
        "topic" => components.len() == 2,
        _ => false,
    };
    if !count_ok || components.iter().any(|part| part.is_empty()) {
        return Err(Refusal::MalformedConversation);
    }
    Ok(kind != "group")
}

/// Whether a persisted target key is restorable: `dm:<address>` or `topic:<address>` with a
/// non-empty address (Python's `kind in {"dm", "topic"} and address`).
fn restorable(conversation_id: &str) -> bool {
    conversation_id
        .split_once(':')
        .is_some_and(|(kind, address)| matches!(kind, "dm" | "topic") && !address.is_empty())
}

fn is_live(session: &BindingSession) -> bool {
    LIVE_SESSION_STATUSES.contains(&session.status.as_str())
}

/// The session when it may hold a conversation: live, and neither comms nor web chat.
fn attachable(session: Option<BindingSession>) -> Result<BindingSession, Refusal> {
    match session {
        Some(session)
            if is_live(&session)
                && !UNATTACHABLE_SOURCES.contains(&session.source.as_str())
                && session.session_type.as_deref() != Some(WEB_CHAT_SESSION_TYPE) =>
        {
            Ok(session)
        }
        _ => Err(Refusal::LiveSessionRequired),
    }
}

/// Whether the session's project is the channel's operator project or its responder's
/// project. Python compares the configured strings with `session.project_id`; native project
/// ids are UUIDs, compared as their hyphenated lowercase text.
fn owns_channel(channel: &ChannelConfig, session: &BindingSession) -> bool {
    let Some(project_id) = session.project_id else {
        return false;
    };
    let project_id = project_id.to_string();
    let chat_project = channel
        .config_json
        .get("responder")
        .and_then(Value::as_object)
        .and_then(|responder| responder.get("project_id"));
    [channel.config_json.get("operator_project_id"), chat_project]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|value| !value.is_empty() && value == project_id)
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
    /// Chooses the live terminal session for the resolved operator conversation.
    pub async fn reconcile_operator(
        &self,
        channel: &ChannelConfig,
        conversation_id: Option<&str>,
        sessions: &dyn crate::inbound::OperatorSessions,
    ) -> Result<Option<Uuid>, BindingError> {
        let Some(conversation_id) = conversation_id else {
            return Ok(None);
        };
        let _gate = self.gate.lock().await;
        let mut holder = self.raw_holder(channel.id, conversation_id);
        if self.is_live_terminal(holder).await? {
            return Ok(holder);
        }
        let Some(project) = channel
            .config_json
            .get("operator_project_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Ok(None);
        };
        let candidates = sessions
            .live_project_sessions(project, crate::telegram_fallback::LIVE_SESSION_LIMIT)
            .await?;
        holder = self.raw_holder(channel.id, conversation_id);
        if self.is_live_terminal(holder).await? {
            return Ok(holder);
        }
        if let Some(holder) = holder {
            self.clear_held(channel.id, conversation_id, holder).await?;
        }
        for candidate in candidates {
            if !sessions.can_auto_attach(&candidate).await? {
                continue;
            }
            let result = match self
                .prepare_attach(channel, conversation_id, candidate.id)
                .await
            {
                Ok(claim) => self.commit(&claim).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => return Ok(Some(candidate.id)),
                Err(BindingError::Refused(_)) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    async fn is_live_terminal(&self, holder: Option<Uuid>) -> Result<bool, StoreError> {
        let Some(holder) = holder else {
            return Ok(false);
        };
        Ok(self.comms.session(holder).await?.is_some_and(|session| {
            is_live(&session)
                && !UNATTACHABLE_SOURCES.contains(&session.source.as_str())
                && session.source != "system"
                && session.session_type.as_deref() != Some(WEB_CHAT_SESSION_TYPE)
        }))
    }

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
    /// non-empty address and whose value is a session UUID. No session is checked here: the
    /// live view checks each one when it is read (see the module's read path). Answers the
    /// restored session ids, first-seen order and without repeats, for the caller to
    /// reconcile through its status-transition handler. A non-Telegram channel restores
    /// nothing.
    pub async fn restore_telegram_targets(&self, channel: &ChannelConfig) -> Vec<Uuid> {
        if channel.channel_type != TELEGRAM {
            return Vec::new();
        }
        let Some(targets) = channel
            .config_json
            .get(TELEGRAM_AGENT_TARGETS)
            .and_then(Value::as_object)
        else {
            return Vec::new();
        };
        let _gate = self.gate.lock().await;
        let mut restored = Vec::new();
        let mut state = self.state();
        for (conversation_id, value) in targets {
            if !restorable(conversation_id) {
                continue;
            }
            let Some(session_id) = value.as_str().and_then(|text| Uuid::parse_str(text).ok())
            else {
                continue;
            };
            let key = BindingKey::new(channel.id, conversation_id);
            state.set_holder(key.clone(), session_id);
            state.managed.insert(key);
            if !restored.contains(&session_id) {
                restored.push(session_id);
            }
        }
        restored
    }

    /// The live holder of the conversation: the raw holder when its session status is live.
    ///
    /// The raw holder is read, the lock dropped, the session looked up, and the raw holder
    /// read again: a holder replaced or removed during the lookup answers `None`.
    pub async fn attached_session(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
    ) -> Result<Option<Uuid>, BindingError> {
        let Some(holder) = self.raw_holder(channel_id, conversation_id) else {
            return Ok(None);
        };
        let session = self.comms.session(holder).await?;
        if !session.as_ref().is_some_and(is_live) {
            return Ok(None);
        }
        if self.raw_holder(channel_id, conversation_id) != Some(holder) {
            return Ok(None);
        }
        Ok(Some(holder))
    }

    /// Every live holder whose channel row exists, in binding order.
    pub async fn list_conversation_attachments(
        &self,
    ) -> Result<Vec<ConversationAttachment>, BindingError> {
        let mut attachments = Vec::new();
        for binding in self.raw_bindings() {
            let live = self
                .attached_session(binding.channel_id, &binding.conversation_id)
                .await?;
            if live != Some(binding.session_id) {
                continue;
            }
            if let Some(channel) = self.comms.channel(binding.channel_id).await? {
                attachments.push(ConversationAttachment {
                    channel: channel.name,
                    conversation_id: binding.conversation_id,
                    session_id: binding.session_id,
                });
            }
        }
        Ok(attachments)
    }

    /// Attaches a live non-comms session to a conversation of an active Telegram channel
    /// whose operator or chat project is the session's project.
    pub async fn attach_conversation(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        // Python's preliminary checks, before the gate: channel, session, ownership, then the
        // unchecked step's id check and the transcript length.
        let channel = self.active_telegram_channel(channel_name).await?;
        let claim = self
            .prepare_attach(&channel, conversation_id, session_id)
            .await?;
        let _gate = self.gate.lock().await;
        self.commit(&claim).await
    }

    async fn prepare_attach(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<Claim, BindingError> {
        let session = attachable(self.comms.session(session_id).await?)?;
        if !owns_channel(channel, &session) {
            return Err(Refusal::ProjectOwnership.into());
        }
        let managed = managed_kind(conversation_id)?;
        let offset = self.offset_of(&session).await;
        Ok(Claim {
            key: BindingKey::new(channel.id, conversation_id),
            session_id,
            managed,
            offset,
            switching: false,
        })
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
        let channel = self
            .comms
            .stored_channel_by_name(channel_name)
            .await?
            .ok_or(Refusal::ChannelNotFound)?;
        let _gate = self.gate.lock().await;
        self.switch_held(channel_name, channel.id, conversation_id, session_id)
            .await
    }

    /// `switch_conversation`'s locked half. The caller holds the gate.
    async fn switch_held(
        &self,
        channel_name: &str,
        channel_id: Uuid,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let key = BindingKey::new(channel_id, conversation_id);
        // Python pops the holder for the switch's duration under its lock, so its readers
        // never see the gap. Natively the readers take no gate, so the holder stays in place
        // and the commit replaces it in one step (see `Claim::switching`).
        let (previous, was_managed) = {
            let state = self.state();
            (state.holder(&key), state.managed.contains(&key))
        };
        let switched = self
            .switch_unchecked(channel_name, conversation_id, session_id)
            .await;
        if let Err(error) = switched {
            // Python's rollback re-inserts the previous holder last.
            let mut state = self.state();
            if let Some(current) = state.remove(&key) {
                state.holders.push((key.clone(), current));
            }
            if !was_managed {
                state.managed.remove(&key);
            }
            return Err(error);
        }
        if let Some(previous) = previous
            && previous != session_id
        {
            self.comms.cancel_transcript_messages(previous).await?;
        }
        Ok(())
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
        let Some(channel) = self.comms.stored_channel_by_name(channel_name).await? else {
            return Ok(false);
        };
        let _gate = self.gate.lock().await;
        self.clear_held(channel.id, conversation_id, expected_session_id)
            .await
    }

    /// The status fallback's guarded switch (Python's `telegram_fallback._switch_if_current`).
    /// Under the gate: `false` when the raw holder is no longer `expected_session_id`, or when
    /// that session is the live holder again (it resumed); otherwise the conversation switches
    /// to `replacement_session_id` as [`Self::switch_conversation`] switches it, rolling back
    /// to the previous holder on failure, and answers `true`. A [`Refusal`] means this
    /// replacement cannot take the conversation; the caller tries the next one.
    ///
    /// Disjointness: the one ungated writer, [`Self::remove_if_held`], refuses every `dm:` and
    /// managed key, and the fallback reaches this method only for `dm:` or managed keys, so
    /// the two never act on the same key.
    pub async fn switch_if_held(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        expected_session_id: Uuid,
        replacement_session_id: Uuid,
    ) -> Result<bool, BindingError> {
        let _gate = self.gate.lock().await;
        if self.raw_holder(channel.id, conversation_id) != Some(expected_session_id) {
            return Ok(false);
        }
        if self.attached_session(channel.id, conversation_id).await? == Some(expected_session_id) {
            return Ok(false);
        }
        self.switch_held(
            &channel.name,
            channel.id,
            conversation_id,
            replacement_session_id,
        )
        .await?;
        Ok(true)
    }

    /// The status fallback's guarded clear (Python's `telegram_fallback._clear_if_ended`).
    /// Under the gate: `false` while `expected_session_id` is the live holder; otherwise the
    /// conversation is cleared as [`Self::clear_conversation_target`] clears it, `true` only
    /// when `expected_session_id` was still the raw holder.
    pub async fn clear_if_ended(
        &self,
        channel: &ChannelConfig,
        conversation_id: &str,
        expected_session_id: Uuid,
    ) -> Result<bool, BindingError> {
        let _gate = self.gate.lock().await;
        if self.attached_session(channel.id, conversation_id).await? == Some(expected_session_id) {
            return Ok(false);
        }
        self.clear_held(channel.id, conversation_id, expected_session_id)
            .await
    }

    /// Detaches `session_id` from the conversation it holds live.
    pub async fn detach_conversation(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let channel = self
            .comms
            .stored_channel_by_name(channel_name)
            .await?
            .ok_or(Refusal::ChannelNotFound)?;
        let _gate = self.gate.lock().await;
        let live = self.attached_session(channel.id, conversation_id).await?;
        if live != Some(session_id) {
            return Err(Refusal::NotAttachedToSession.into());
        }
        self.clear_held(channel.id, conversation_id, session_id)
            .await?;
        Ok(())
    }

    /// The conversation on the channel that `session_id` holds live, if any.
    pub async fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<String>, BindingError> {
        for binding in self.raw_bindings() {
            if binding.channel_id != channel_id || binding.session_id != session_id {
                continue;
            }
            let live = self
                .attached_session(channel_id, &binding.conversation_id)
                .await?;
            if live == Some(session_id) {
                return Ok(Some(binding.conversation_id));
            }
        }
        Ok(None)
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

    /// Removes the conversation's raw holder only when it is `session_id` (Python's fallback
    /// `_conversation_attachments.pop`), for a key that is neither `dm:` nor managed; any
    /// other key is refused with `false` and left alone.
    ///
    /// Disjointness: this is the one writer that takes no gate. The fallback calls it only for
    /// keys that are neither `dm:` nor managed, and reaches [`Self::switch_if_held`] only for
    /// `dm:` or managed keys, so a gated switch never sees this removal on its key.
    pub fn remove_if_held(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
        session_id: Uuid,
    ) -> bool {
        // One guard covers the refusal check and the removal, so no managed flag can be set
        // between them.
        let mut state = self.state();
        if conversation_id.starts_with("dm:")
            || state
                .managed
                .contains(&BindingKey::new(channel_id, conversation_id))
        {
            return false;
        }
        state.remove_if_holder(channel_id, conversation_id, session_id)
    }

    /// Removes the conversation's raw holder only when it is `session_id`, whatever the key.
    fn remove_held_unchecked(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
        session_id: Uuid,
    ) -> bool {
        self.state()
            .remove_if_holder(channel_id, conversation_id, session_id)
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

    /// The active channel named `channel_name` when it is a Telegram channel.
    async fn active_telegram_channel(
        &self,
        channel_name: &str,
    ) -> Result<ChannelConfig, BindingError> {
        match self.comms.active_channel(channel_name).await? {
            Some(channel) if channel.channel_type == TELEGRAM => Ok(channel),
            _ => Err(Refusal::TelegramChannelRequired.into()),
        }
    }

    /// The session's transcript length, 0 without a transcript path.
    async fn offset_of(&self, session: &BindingSession) -> u64 {
        match session.transcript_path.as_deref() {
            Some(path) if !path.is_empty() => self.comms.transcript_offset(path).await,
            _ => 0,
        }
    }

    /// Python's `_attach_conversation_unchecked` as switch calls it: no project check, and
    /// the claim replaces the holder (see `Claim::switching`). The caller holds the gate.
    async fn switch_unchecked(
        &self,
        channel_name: &str,
        conversation_id: &str,
        session_id: Uuid,
    ) -> Result<(), BindingError> {
        let channel = self.active_telegram_channel(channel_name).await?;
        let managed = managed_kind(conversation_id)?;
        let session = attachable(self.comms.session(session_id).await?)?;
        let offset = self.offset_of(&session).await;
        let claim = Claim {
            key: BindingKey::new(channel.id, conversation_id),
            session_id,
            managed,
            offset,
            switching: true,
        };
        self.commit(&claim).await
    }

    /// The locked half of `_attach_conversation_unchecked`. The caller holds the gate; the
    /// holder checks read the raw holders here, under it.
    async fn commit(&self, claim: &Claim) -> Result<(), BindingError> {
        let key = &claim.key;
        let conversation_id = key.conversation_id.as_str();
        let session_id = claim.session_id;
        if !claim.switching {
            let holder = self
                .attached_session(key.channel_id, conversation_id)
                .await?;
            if holder.is_some_and(|holder| holder != session_id) {
                return Err(Refusal::HeldByAnotherSession.into());
            }
        }
        {
            let mut state = self.state();
            if state.holds_elsewhere(key, session_id) {
                return Err(Refusal::SessionAttachedElsewhere.into());
            }
            if claim.switching || state.holder(key) != Some(session_id) {
                state.mirror_offsets.insert(session_id, claim.offset);
            }
        }
        if claim.managed {
            self.comms
                .set_telegram_agent_target(key.channel_id, conversation_id, Some(session_id))
                .await?;
            self.state().managed.insert(key.clone());
        }
        let is_new_holder = claim.switching || self.state().holder(key) != Some(session_id);
        if is_new_holder {
            self.comms.cancel_transcript_messages(session_id).await?;
        }
        let mut state = self.state();
        if claim.switching {
            // Python's pop-then-assign: the key goes last.
            state.remove(key);
            state.holders.push((key.clone(), session_id));
        } else {
            state.set_holder(key.clone(), session_id);
        }
        Ok(())
    }

    /// `clear_conversation_target`'s locked half. The caller holds the gate.
    async fn clear_held(
        &self,
        channel_id: Uuid,
        conversation_id: &str,
        expected_session_id: Uuid,
    ) -> Result<bool, BindingError> {
        if self.raw_holder(channel_id, conversation_id) != Some(expected_session_id) {
            return Ok(false);
        }
        self.comms
            .cancel_transcript_messages(expected_session_id)
            .await?;
        let key = BindingKey::new(channel_id, conversation_id);
        let managed = self.state().managed.contains(&key);
        if managed {
            self.comms
                .set_telegram_agent_target(channel_id, conversation_id, None)
                .await?;
            self.state().managed.remove(&key);
        }
        // Only a raw removal can have run since the check, and it removes only this holder.
        self.remove_held_unchecked(channel_id, conversation_id, expected_session_id);
        Ok(true)
    }
}
