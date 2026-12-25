//! The native plan reader's byte budget. Production registry admission belongs to S3-DELETE,
//! after the last Python reader that refuses unknown shared configuration keys is withdrawn.

use serde_json::Value;

pub const KEY: &str = "gobby-tasks.plan_file_max_bytes";
pub const DEFAULT: u64 = 8 * 1024 * 1024;
pub const MINIMUM: u64 = 1;
pub const MAXIMUM: u64 = 64 * 1024 * 1024;

/// Resolve one published value, applying the bounded default to missing or invalid data.
pub fn effective(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_u64)
        .filter(|bytes| (MINIMUM..=MAXIMUM).contains(bytes))
        .unwrap_or(DEFAULT)
}
