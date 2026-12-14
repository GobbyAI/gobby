//! Synchronous quota detection for raw transcript records.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

/// Reports whether a transcript record contains a quota reading for the provider.
pub fn reads_quota(
    _provider: &str,
    _record: &Map<String, Value>,
    _observed_at: DateTime<Utc>,
) -> bool {
    false
}
