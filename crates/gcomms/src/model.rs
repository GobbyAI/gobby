//! Row types of the communications tables, as Python's `communications/models.py` reads them.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The direction a message travelled, `comms_messages_direction_check`'s two values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Inbound,
    Outbound,
}

impl Direction {
    /// The stored spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbound => "inbound",
            Self::Outbound => "outbound",
        }
    }
}

/// One `comms_messages` row: every column, as Python's `CommsMessage` carries it.
/// `channel_id` is always the internal `comms_channels.id`, never a platform channel.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommsMessage {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub direction: Direction,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub identity_id: Option<Uuid>,
    pub content_type: String,
    pub platform_message_id: Option<String>,
    pub platform_thread_id: Option<String>,
    pub session_id: Option<Uuid>,
    pub status: String,
    pub error: Option<String>,
    pub metadata_json: Value,
}

/// The `comms_identities` columns Python's `list_identities` answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsIdentity {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub external_user_id: String,
    pub external_username: Option<String>,
    pub session_id: Option<Uuid>,
}

/// One `comms_channels` row, as Python's `ChannelConfig` carries it.
#[derive(Clone, PartialEq)]
pub struct ChannelConfig {
    pub id: Uuid,
    pub channel_type: String,
    pub name: String,
    /// The nullable column read as Python's `bool()` reads it: NULL is false.
    pub enabled: bool,
    pub config_json: Map<String, Value>,
    pub webhook_secret: Option<String>,
}

/// Prints the webhook secret as redacted and only the configuration's keys, since a
/// configuration value can be a credential.
impl std::fmt::Debug for ChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelConfig")
            .field("id", &self.id)
            .field("channel_type", &self.channel_type)
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("config_keys", &self.config_json.keys().collect::<Vec<_>>())
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl CommsMessage {
    /// `created_at` as Python's `datetime.isoformat()` writes it.
    pub fn python_created_at(&self) -> String {
        python_isoformat(&self.created_at)
    }
}

/// A UTC instant as Python's `datetime.isoformat()` writes it: microseconds, and no fraction
/// when the microsecond is 0.
pub fn python_isoformat(instant: &DateTime<Utc>) -> String {
    instant
        .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
        .to_string()
        .replacen(".000000+", "+", 1)
}
