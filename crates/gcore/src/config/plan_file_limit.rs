//! The native plan reader's byte budget. Deploy the registry key and the Python
//! config field in the same generation so both readers accept stored values.

use serde_json::Value;

use super::runtime_contract::exact_key_default;

pub const KEY: &str = "gobby-tasks.plan_file_max_bytes";

/// Resolve a published integer, saturating at the largest representable byte count.
pub fn effective(value: Option<&Value>) -> u64 {
    if let Some(value) = value {
        if let Some(bytes) = value.as_u64() {
            return bytes;
        }
        // The carrier has already validated that a published value is an integer.
        if value.as_f64().is_some_and(|bytes| bytes >= u64::MAX as f64) {
            return u64::MAX;
        }
    }
    exact_key_default(KEY)
        .and_then(Value::as_u64)
        .expect("the plan file limit has a registered unsigned default")
}
