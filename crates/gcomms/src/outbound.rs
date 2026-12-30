//! What an outbound send records and where it goes, as Python's `OutboundCommunications`
//! decides it (`src/gobby/communications/outbound.py`): the effective metadata, the thread,
//! the channel's rate limit, and the message row before and after delivery.

pub mod transcript;

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::attachment_send::positive_setting;
use crate::model::{ChannelConfig, CommsMessage, strip_sink_metadata};
use crate::rate_limiter::{DEFAULT_BURST, DEFAULT_RATE_PER_MINUTE};
use crate::runtime::python_repr;
use crate::store::{StoreError, insert_message_in};
use crate::telegram_adapter::truthy;

const DESTINATION: &str = "platform_destination";
const THREAD: &str = "thread_id";
const SENDER_LABEL: &str = "telegram_sender_label";

/// What the daemon knows about a send's session, for [`effective_metadata`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionFacts {
    /// The conversation the session is attached to: `dm:<chat>` or `topic:<chat>:<thread>`.
    pub attached: Option<String>,
    /// The `conversation_reference` of the session's identity on the channel.
    pub reference: Option<Value>,
    /// The daemon's own Telegram sender label.
    pub sender_label: Option<String>,
}

/// The stored file of an attachment send. Its local path is never recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundFile {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: usize,
}

/// How a send ended.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboundResult {
    pub status: &'static str,
    pub error: Option<String>,
    pub platform_message_id: Option<String>,
    pub metadata: Map<String, Value>,
}

/// The metadata a send is stored and delivered with.
pub fn effective_metadata(
    channel: &ChannelConfig,
    facts: &SessionFacts,
    mut metadata: Map<String, Value>,
) -> Map<String, Value> {
    if channel.channel_type == "telegram" {
        match &facts.sender_label {
            Some(label) => metadata.insert(SENDER_LABEL.into(), Value::String(label.clone())),
            None => metadata.remove(SENDER_LABEL),
        };
    }
    if let Some(attached) = &facts.attached {
        let (kind, destination) = attached.split_once(':').unwrap_or((attached, ""));
        let (chat, thread) = destination.split_once(':').unwrap_or((destination, ""));
        set_missing(&mut metadata, DESTINATION, &Value::String(chat.to_owned()));
        if kind == "topic" {
            set_missing(&mut metadata, THREAD, &Value::String(thread.to_owned()));
        }
    }
    if let Some(default) = channel.config_json.get("default_destination")
        && truthy(default)
    {
        set_missing(&mut metadata, DESTINATION, default);
    }
    if let Some(reference) = &facts.reference
        && let Some(fields) = reference.as_object()
    {
        set_missing(&mut metadata, "conversation_reference", reference);
        for (field, key) in [
            ("conversation_id", DESTINATION),
            ("service_url", "service_url"),
        ] {
            let empty = !metadata.get(key).is_some_and(truthy);
            if let Some(value) = fields.get(field)
                && truthy(value)
                && empty
            {
                metadata.insert(key.to_owned(), value.clone());
            }
        }
    }
    metadata
}

fn set_missing(metadata: &mut Map<String, Value>, key: &str, value: &Value) {
    if !metadata.contains_key(key) {
        metadata.insert(key.to_owned(), value.clone());
    }
}

/// The platform thread a send goes to, from its effective metadata or the tracked thread.
pub fn thread_id(metadata: &Map<String, Value>, tracked: Option<&str>) -> Option<String> {
    match metadata.get(THREAD) {
        Some(thread) => thread
            .as_str()
            .map(str::trim)
            .filter(|thread| !thread.is_empty())
            .map(str::to_owned),
        None => tracked.map(str::to_owned),
    }
}

/// An agent's metadata without the keys that only the daemon may write.
pub fn agent_metadata(mut metadata: Map<String, Value>, attachment: bool) -> Map<String, Value> {
    metadata.retain(|key, _| match key.as_str() {
        "callback_ttl_seconds" => true,
        "agent_channel_id"
        | "operator_pending"
        | "pending_question_id"
        | crate::teams::TEAMS_REPLY_SERVICE_URL => false,
        "inline_keyboard" => !attachment,
        key => !key.starts_with("callback_") && !key.starts_with("transcript_"),
    });
    strip_sink_metadata(&mut metadata);
    metadata
}

/// A channel's messages a minute and burst.
pub fn rate_limits(epoch: &ConfigEpoch, channel: &ChannelConfig) -> (u32, u32) {
    let limit = |name: &str, fallback: u32| {
        let positive = |value: u64| u32::try_from(value).ok().filter(|&value| value > 0);
        channel
            .config_json
            .get(name)
            .and_then(Value::as_u64)
            .and_then(positive)
            .or_else(|| {
                positive_setting(epoch, &format!("communications.channel_defaults.{name}"))
                    .and_then(positive)
            })
            .unwrap_or(fallback)
    };
    (
        limit("rate_limit_per_minute", DEFAULT_RATE_PER_MINUTE),
        limit("burst", DEFAULT_BURST),
    )
}

/// Stores a pending message, and its file, in one transaction.
pub async fn insert_outbound(
    pool: &Pool,
    message: &CommsMessage,
    file: Option<&OutboundFile>,
) -> Result<(), StoreError> {
    pool.transaction(None, async move |tx| {
        insert_outbound_in(tx, message, file).await
    })
    .await
}

/// Insert the pending send and its optional attachment metadata in the caller's transaction.
pub async fn insert_outbound_in(
    tx: &Transaction<'_>,
    message: &CommsMessage,
    file: Option<&OutboundFile>,
) -> Result<(), StoreError> {
    insert_message_in(tx, message).await?;
    if let Some(file) = file {
        let size_bytes = i32::try_from(file.size_bytes).map_err(|_| StoreError::Insert)?;
        tx.execute(
            "INSERT INTO comms_attachments \
             (id, machine_id, message_id, filename, content_type, size_bytes) \
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[
                &file.id,
                &file.machine_id,
                &message.id,
                &file.filename,
                &file.content_type,
                &size_bytes,
            ],
        )
        .await?;
    }
    Ok(())
}

/// Check that the stored, enabled channel still belongs to the bound adapter's ID.
pub async fn stored_channel_matches(
    tx: &Transaction<'_>,
    channel: &ChannelConfig,
) -> Result<bool, StoreError> {
    let row = tx
        .query_opt(
            "SELECT id FROM comms_channels WHERE name = $1 AND channel_type = $2 AND enabled",
            &[&channel.name, &channel.channel_type],
        )
        .await?;
    let id = row.map(|row| row.try_get::<_, Uuid>(0)).transpose()?;
    Ok(id == Some(channel.id))
}

/// Stores how a pending message ended. False when no pending row has that id. The row's own
/// metadata wins: a button press or a keyboard edit may have written to it during the send.
pub async fn finish_outbound(
    pool: &Pool,
    message: Uuid,
    result: &OutboundResult,
) -> Result<bool, StoreError> {
    let mut metadata = result.metadata.clone();
    strip_sink_metadata(&mut metadata);
    let metadata = Value::Object(metadata);
    pool.transaction(None, async move |tx| {
        let updated = tx
            .execute(
                "UPDATE comms_messages \
                 SET status = $2, error = $3, platform_message_id = $4, \
                     metadata_json = $5::jsonb || metadata_json \
                 WHERE id = $1 AND direction = 'outbound' AND status = 'pending'",
                &[
                    &message,
                    &result.status,
                    &result.error,
                    &result.platform_message_id,
                    &metadata,
                ],
            )
            .await?;
        Ok(updated == 1)
    })
    .await
}

/// Whether a session has exactly this id.
pub async fn session_exists(pool: &Pool, session: Uuid) -> Result<bool, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt("SELECT 1 FROM sessions WHERE id = $1", &[&session])
        .await?;
    Ok(row.is_some())
}

/// Python's refusal of a session id that no session has.
pub fn unknown_session(session: &str) -> String {
    format!("Unknown session {}", python_repr(session))
}

/// The `conversation_reference` of the session's identity on the channel.
pub async fn identity_reference(
    pool: &Pool,
    channel: Uuid,
    session: Uuid,
) -> Result<Option<Value>, StoreError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT metadata_json->'conversation_reference' FROM comms_identities \
             WHERE channel_id = $1 AND session_id = $2 LIMIT 1",
            &[&channel, &session],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?.flatten())
}
