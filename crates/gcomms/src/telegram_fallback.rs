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
//! Logs carry only the ended session's UUID and the channel's UUID, and name a failure by its
//! kind (`store`, `refused`, `unsupported` or `send`), never by its text. Unlike Python's log
//! text, they never name the conversation id, chat id or thread id, and never carry message
//! text; those ids appear only in the notice's send metadata. The ended session's project only
//! orders the candidates, same-project first; it never decides whether one may attach.

use serde_json::{Map, Value};
use uuid::Uuid;

use gobby_core::route_family::BoxFut;

use crate::attachments::{BindingError, ConversationBindings, RawBinding};
use crate::model::ChannelConfig;
use crate::send::SendError;
use crate::store::StoreError;
use crate::telegram_actions::LIVE_SESSION_STATUSES;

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
    if let Err(failure) = reconcile(bindings, comms, ended).await {
        tracing::error!(
            session = %ended.session_id,
            error_kind = failure.0,
            "failed to reconcile Telegram targets"
        );
    }
}

/// The only channel type the fallback rebinds.
const TELEGRAM: &str = "telegram";

/// A failure, reduced to its kind when it is converted: the error's text, which may name a
/// conversation, never reaches a log.
struct Failure(&'static str);

impl From<StoreError> for Failure {
    fn from(_: StoreError) -> Self {
        Self("store")
    }
}

impl From<BindingError> for Failure {
    fn from(error: BindingError) -> Self {
        Self(match error {
            BindingError::Store(_) => "store",
            BindingError::Refused(_) => "refused",
            BindingError::Unsupported => "unsupported",
        })
    }
}

impl From<SendError> for Failure {
    fn from(_: SendError) -> Self {
        Self("send")
    }
}

/// What the ended session's record and lineage decide.
pub(crate) struct Lineage {
    /// An operator-owned terminal session that can resume: its managed holders are kept.
    pub(crate) resumable: bool,
    /// The last live native-clear successor, tried before every candidate.
    successor: Option<Uuid>,
}

/// Where each held conversation may go, and the notice sent when none takes it.
struct Plan {
    targets: Vec<Uuid>,
    notice: &'static str,
}

fn is_live(session: &FallbackSession) -> bool {
    LIVE_SESSION_STATUSES.contains(&session.status.as_str())
}

/// Python's `_fallback_telegram_targets`.
async fn reconcile(
    bindings: &ConversationBindings,
    comms: &dyn FallbackComms,
    ended: &SessionEnded,
) -> Result<(), Failure> {
    let Some(lineage) = lineage(comms, ended.session_id).await? else {
        return Ok(());
    };
    let attached = scan(bindings, ended.session_id, lineage.resumable);
    if attached.is_empty() {
        return Ok(());
    }
    let candidates = candidates(comms, ended).await?;
    let notice = if candidates.is_empty() {
        NO_ELIGIBLE_RUNNING_NOTICE
    } else {
        NO_ELIGIBLE_AVAILABLE_NOTICE
    };
    let plan = Plan {
        targets: lineage.successor.into_iter().chain(candidates).collect(),
        notice,
    };
    for (channel_id, conversation_id) in &attached {
        let rebound = rebind(
            bindings,
            comms,
            ended.session_id,
            *channel_id,
            conversation_id,
            &plan,
        )
        .await;
        if let Err(failure) = rebound {
            tracing::error!(
                session = %ended.session_id,
                channel = %channel_id,
                error_kind = failure.0,
                "failed to rebind a Telegram conversation"
            );
        }
    }
    Ok(())
}

/// Reads the ended session, then, only while it looks resumable, its clear-attempt marker and
/// its children. `None` while the session is live again: a queued end can arrive after the
/// provider resumed. The one resumability decision, shared with
/// [`ConversationBindings::reconcile_operator`].
pub(crate) async fn lineage(
    comms: &dyn FallbackComms,
    session_id: Uuid,
) -> Result<Option<Lineage>, StoreError> {
    let session = comms.session(session_id).await?;
    if session.as_ref().is_some_and(is_live) {
        return Ok(None);
    }
    let not_resumable = Lineage {
        resumable: false,
        successor: None,
    };
    let Some(session) = session.filter(|session| {
        session.status == "expired"
            && session.session_type.as_deref() == Some("terminal")
            && session.agent_run_id.is_none()
    }) else {
        return Ok(Some(not_resumable));
    };
    // A marker-bearing clear can fall back to a definition-authorized seat.
    if matches!(
        comms.clear_attempt(session_id).await?,
        Some(Value::Object(_))
    ) {
        return Ok(Some(not_resumable));
    }
    // A native clear may link a successor without staging a marker; same-depth terminal
    // lineage tells it apart from a spawned child.
    let successors: Vec<FallbackSession> = comms
        .children(session_id)
        .await?
        .into_iter()
        .filter(|child| is_clear_successor(&session, child))
        .collect();
    if successors.is_empty() {
        return Ok(Some(Lineage {
            resumable: true,
            successor: None,
        }));
    }
    let successor = successors
        .into_iter()
        .rev()
        .find(is_live)
        .map(|child| child.id);
    Ok(Some(Lineage {
        resumable: false,
        successor,
    }))
}

fn is_clear_successor(session: &FallbackSession, child: &FallbackSession) -> bool {
    child.session_type.as_deref() == Some("terminal")
        && child.agent_depth == session.agent_depth
        && child.agent_run_id.is_none()
        && child.source == session.source
        && child.machine_id == session.machine_id
        && child.project_id == session.project_id
}

/// Sorts the ended session's raw holders: a `dm:` or managed one is answered for rebinding, a
/// `group` one is dropped from memory. A resumable session keeps its managed holders.
fn scan(bindings: &ConversationBindings, ended: Uuid, resumable: bool) -> Vec<(Uuid, String)> {
    let mut attached = Vec::new();
    for RawBinding {
        channel_id,
        conversation_id,
        session_id,
        managed,
    } in bindings.raw_bindings()
    {
        if session_id != ended || (resumable && managed) {
            continue;
        }
        if conversation_id.starts_with("dm:") || managed {
            attached.push((channel_id, conversation_id));
        } else {
            // Refuses a key that became managed since the snapshot.
            bindings.remove_if_held(channel_id, &conversation_id, ended);
        }
    }
    attached
}

/// The live sessions operator routing lets attach, same-project first and otherwise in the
/// store's order. The project only orders them.
async fn candidates(comms: &dyn FallbackComms, ended: &SessionEnded) -> Result<Vec<Uuid>, Failure> {
    let mut eligible = Vec::new();
    for session in comms.live_sessions(LIVE_SESSION_LIMIT).await? {
        if comms.can_auto_attach(&session).await? {
            eligible.push(session);
        }
    }
    eligible.sort_by_key(|session| session.project_id != ended.project_id);
    Ok(eligible.into_iter().map(|session| session.id).collect())
}

/// Hands one conversation to the first target that takes it; when none does and the ended
/// session still held it, clears it and tells the chat. A refusal moves to the next target;
/// any other failure abandons this conversation.
async fn rebind(
    bindings: &ConversationBindings,
    comms: &dyn FallbackComms,
    ended: Uuid,
    channel_id: Uuid,
    conversation_id: &str,
    plan: &Plan,
) -> Result<(), Failure> {
    let Some(channel) = comms.channel(channel_id).await? else {
        return Ok(());
    };
    if channel.channel_type != TELEGRAM {
        return Ok(());
    }
    for &target in &plan.targets {
        match bindings
            .switch_if_held(&channel, conversation_id, ended, target)
            .await
        {
            Err(BindingError::Refused(_)) => {}
            Err(error) => return Err(error.into()),
            Ok(switched) => {
                if !switched {
                    tracing::debug!(
                        session = %ended,
                        channel = %channel_id,
                        "Telegram target changed before fallback"
                    );
                }
                return Ok(());
            }
        }
    }
    if !bindings
        .clear_if_ended(&channel, conversation_id, ended)
        .await?
    {
        return Ok(());
    }
    let Some(metadata) = notice_metadata(conversation_id) else {
        return Ok(());
    };
    comms
        .send_message(&channel.name, plan.notice, metadata)
        .await?;
    Ok(())
}

/// The notice's destination: the chat id, and for a topic its thread id (Python's two
/// `partition(":")` calls). `None` without a chat id.
fn notice_metadata(conversation_id: &str) -> Option<Map<String, Value>> {
    let (kind, address) = conversation_id
        .split_once(':')
        .unwrap_or((conversation_id, ""));
    let (chat_id, thread_id) = address.split_once(':').unwrap_or((address, ""));
    if chat_id.is_empty() {
        return None;
    }
    let mut metadata = Map::new();
    metadata.insert(
        "platform_destination".to_owned(),
        Value::String(chat_id.to_owned()),
    );
    if kind == "topic" && !thread_id.is_empty() {
        metadata.insert("thread_id".to_owned(), Value::String(thread_id.to_owned()));
    }
    Some(metadata)
}
