//! The bound on this process's re-handshakes, read once from the daemon's runtime config.
//!
//! The re-handshake runs after the managed capability expired, when the held credential
//! can no longer read the config. So the dialer reads it beforehand, with its first tool
//! lookup, and keeps it. A missing, failed or invalid read leaves the default.

use gobby_core::grant::{
    DEFAULT_HANDSHAKE_BOUND, RUNTIME_HANDSHAKE_TIMEOUT_KEY, parse_handshake_bound,
};
use serde_json::Value;
use std::time::Duration;

/// The bound on the config read itself.
pub(crate) const CONFIG_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// The bound a runtime config answer publishes, else the default.
pub(crate) fn from_config_answer(answer: &Value) -> Duration {
    answer["settings"][RUNTIME_HANDSHAKE_TIMEOUT_KEY]
        .as_str()
        .and_then(parse_handshake_bound)
        .unwrap_or(DEFAULT_HANDSHAKE_BOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_published_bound_is_used_and_anything_else_is_the_default() {
        let bound = |settings: Value| from_config_answer(&json!({"settings": settings}));
        assert_eq!(
            bound(json!({RUNTIME_HANDSHAKE_TIMEOUT_KEY: "1"})),
            Duration::from_secs(1)
        );
        for invalid in [
            json!({}),
            json!({RUNTIME_HANDSHAKE_TIMEOUT_KEY: "0"}),
            json!({RUNTIME_HANDSHAKE_TIMEOUT_KEY: "1000"}),
            json!({RUNTIME_HANDSHAKE_TIMEOUT_KEY: 1}),
        ] {
            assert_eq!(bound(invalid), DEFAULT_HANDSHAKE_BOUND);
        }
        assert_eq!(
            from_config_answer(&json!({"success": false, "error": "refused"})),
            DEFAULT_HANDSHAKE_BOUND
        );
    }
}
