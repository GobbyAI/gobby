//! What an outbound send records and where it goes, as Python's `OutboundCommunications`
//! decides it (`src/gobby/communications/outbound.py`): the effective metadata, the thread,
//! the channel's rate limit, and the message row before and after delivery.

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{ChannelConfig, CommsMessage};
use crate::rate_limiter::{DEFAULT_BURST, DEFAULT_RATE_PER_MINUTE};
use crate::store::StoreError;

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
    _channel: &ChannelConfig,
    _facts: &SessionFacts,
    metadata: Map<String, Value>,
) -> Map<String, Value> {
    metadata
}

/// The platform thread a send goes to, from its effective metadata or the tracked thread.
pub fn thread_id(_metadata: &Map<String, Value>, _tracked: Option<&str>) -> Option<String> {
    None
}

/// An agent's metadata without the keys that only the daemon may write.
pub fn agent_metadata(metadata: Map<String, Value>, _attachment: bool) -> Map<String, Value> {
    metadata
}

/// A channel's messages a minute and burst.
pub fn rate_limits(_epoch: &ConfigEpoch, _channel: &ChannelConfig) -> (u32, u32) {
    (DEFAULT_RATE_PER_MINUTE, DEFAULT_BURST)
}

/// Stores a pending message, and its file, in one transaction.
pub async fn insert_outbound(
    _pool: &Pool,
    _message: &CommsMessage,
    _file: Option<&OutboundFile>,
) -> Result<(), StoreError> {
    Ok(())
}

/// Stores how a pending message ended. False when no pending row has that id.
pub async fn finish_outbound(
    _pool: &Pool,
    _message: Uuid,
    _result: &OutboundResult,
) -> Result<bool, StoreError> {
    Ok(false)
}

/// Whether a session has exactly this id.
pub async fn session_exists(_pool: &Pool, _session: Uuid) -> Result<bool, StoreError> {
    Ok(false)
}

/// The `conversation_reference` of the session's identity on the channel.
pub async fn identity_reference(
    _pool: &Pool,
    _channel: Uuid,
    _session: Uuid,
) -> Result<Option<Value>, StoreError> {
    Ok(None)
}
