//! The native grant and credential lifetime, read from the published gobby-config key
//! `runtime_grant_lifetime_seconds` (#27038). A changed value is prospective: it applies to
//! grants and credentials issued after the change, never to ones already signed.

use std::time::Duration;

use serde_json::Value;

use crate::config::ActiveState;

/// The gobby-config key (DaemonConfig.runtime_grant_lifetime_seconds, src/gobby/config/app.py).
pub(crate) const KEY: &str = "runtime_grant_lifetime_seconds";

/// The lifetime when the key is missing or its stored value is invalid.
const DEFAULT_SECONDS: i64 = 3600;

/// The upper bound: migration 512's 24 h reuse ceiling, the registry's `le=86400`.
const MAX_SECONDS: i64 = 86_400;

/// A stored value outside the key's contract: not an integer in 1..=86400.
#[derive(Debug, PartialEq)]
pub(crate) struct Invalid(String);

impl Invalid {
    /// The warning the reader logs, naming the key and the stored value.
    pub(crate) fn invalid_message(&self) -> String {
        format!(
            "{KEY} must be an integer from 1 to {MAX_SECONDS}, got {}; using {DEFAULT_SECONDS}",
            self.0
        )
    }
}

/// A missing value is the default; a JSON integer in 1..=86400 is the lifetime in seconds.
pub(crate) fn parse(value: Option<&Value>) -> Result<i64, Invalid> {
    let Some(value) = value else {
        return Ok(DEFAULT_SECONDS);
    };
    value
        .as_i64()
        .filter(|seconds| (1..=MAX_SECONDS).contains(seconds))
        .ok_or_else(|| Invalid(value.to_string()))
}

/// The published lifetime in seconds. An invalid stored value logs a warning naming the key and
/// falls back to the default.
pub(crate) fn grant_lifetime_seconds(active: &ActiveState) -> i64 {
    parse(active.document.active_values.get(KEY)).unwrap_or_else(|invalid| {
        tracing::warn!(target: "gobby.runtime", "{}", invalid.invalid_message());
        DEFAULT_SECONDS
    })
}

/// [`grant_lifetime_seconds`] as a duration, for credential expiry.
pub(crate) fn grant_lifetime(active: &ActiveState) -> Duration {
    Duration::from_secs(grant_lifetime_seconds(active).unsigned_abs())
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::*;
    use crate::config::StateDocument;

    fn active(values: Map<String, Value>) -> ActiveState {
        ActiveState {
            revision: 1,
            document: StateDocument {
                desired_values: Map::new(),
                active_values: values,
                desired_overrides: Map::new(),
                pending_restart_keys: Vec::new(),
                failed_live_keys: Default::default(),
                desired_bindings: Default::default(),
                active_bindings: Default::default(),
            },
        }
    }

    fn with(value: Value) -> ActiveState {
        active(Map::from_iter([(KEY.to_owned(), value)]))
    }

    /// R5/R6 (#27038 5341): a missing key is the default, and the bounds are inclusive.
    #[test]
    fn missing_is_the_default_and_the_bounds_are_inclusive() {
        assert_eq!(parse(None), Ok(3600));
        assert_eq!(grant_lifetime_seconds(&active(Map::new())), 3600);
        for seconds in [1, 900, 86_400] {
            assert_eq!(parse(Some(&json!(seconds))), Ok(seconds));
            assert_eq!(grant_lifetime_seconds(&with(json!(seconds))), seconds);
        }
        assert_eq!(grant_lifetime(&with(json!(900))), Duration::from_secs(900));
    }

    /// R6 (#27038 5341): each invalid stored value is refused by parse, read as the default, and
    /// named in a message that carries the key.
    #[test]
    fn invalid_stored_values_fall_back_to_the_default() {
        for value in [
            json!(0),
            json!(-1),
            json!(86_401),
            json!(1.5),
            json!("x"),
            json!("900"),
            Value::Null,
        ] {
            let invalid = parse(Some(&value)).expect_err(&format!("{value} is refused"));
            assert!(
                invalid.invalid_message().contains(KEY),
                "{value}: {}",
                invalid.invalid_message()
            );
            assert_eq!(grant_lifetime_seconds(&with(value)), 3600);
        }
    }
}
