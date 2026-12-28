//! Row types of the communications tables, as Python's `communications/models.py` reads them.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::inbound::files::ATTACHMENT_SHA256_KEY;
use crate::inbound::{OFFLINE_NOTICE_KEY, OPERATOR_QUESTION_KEY};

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
    #[serde(serialize_with = "serialize_message_metadata")]
    pub metadata_json: Value,
}

pub(crate) const SINK_METADATA_KEYS: [&str; 3] = [
    ATTACHMENT_SHA256_KEY,
    OFFLINE_NOTICE_KEY,
    OPERATOR_QUESTION_KEY,
];

pub(crate) fn strip_sink_metadata(metadata: &mut Map<String, Value>) {
    for key in SINK_METADATA_KEYS {
        metadata.remove(key);
    }
}

/// Exclude sink-owned metadata from untrusted writes and public projections.
pub(crate) fn without_sink_metadata(metadata: &Value) -> Cow<'_, Value> {
    match metadata.as_object() {
        Some(values)
            if SINK_METADATA_KEYS
                .iter()
                .any(|key| values.contains_key(*key)) =>
        {
            let mut values = values.clone();
            strip_sink_metadata(&mut values);
            Cow::Owned(Value::Object(values))
        }
        _ => Cow::Borrowed(metadata),
    }
}

fn serialize_message_metadata<S: Serializer>(
    metadata: &Value,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    without_sink_metadata(metadata).serialize(serializer)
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

    /// Delivery state of a responder-delivered decision answer, else `None` (Python's
    /// `answer_outcome`).
    pub fn answer_outcome(&self) -> Option<&str> {
        self.metadata_json
            .get("answer_outcome")
            .and_then(Value::as_str)
    }

    /// Which delivery attempt of a decision answer is current; 1 until a retry, and 1 for a
    /// stored value that is not an integer (a boolean included) or does not fit an `i64`.
    pub fn answer_attempt(&self) -> i64 {
        self.metadata_json
            .get("answer_attempt")
            .and_then(Value::as_i64)
            .unwrap_or(1)
    }

    /// The answer status its decision message should show, or `None` when it needs none. A
    /// first attempt that is pending, running or delivered looks like any answered decision;
    /// every other state is shown on the decision message.
    pub fn answer_status_key(&self) -> Option<String> {
        let outcome = self.answer_outcome()?;
        let attempt = self.answer_attempt();
        let shown = matches!(outcome, "failed" | "in_doubt" | "blocked")
            || (attempt > 1 && matches!(outcome, "pending" | "delivered"));
        shown.then(|| format!("{attempt}:{outcome}"))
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
