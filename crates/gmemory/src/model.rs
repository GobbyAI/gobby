use chrono::{DateTime, SecondsFormat};
use serde_json::Value;

// PostgreSQL trims fractional trailing zeros. Python's datetime ISO encoding uses
// six digits when microseconds are present and none for an integral second.
pub(crate) fn normalize_timestamps(record: &mut Value) -> Result<(), chrono::ParseError> {
    for field in [
        "created_at",
        "updated_at",
        "last_accessed_at",
        "last_surfaced_at",
        "deleted_at",
        "last_dreamed_at",
    ] {
        let Some(slot) = record.get_mut(field) else {
            continue;
        };
        let Some(timestamp) = slot.as_str() else {
            continue;
        };
        let timestamp = DateTime::parse_from_rfc3339(timestamp)?;
        let precision = if timestamp.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        };
        *slot = Value::String(timestamp.to_rfc3339_opts(precision, false));
    }
    Ok(())
}
