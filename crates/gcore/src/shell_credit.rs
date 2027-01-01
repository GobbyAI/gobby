//! When the files of a completed shell call can still be credited to its session.
//!
//! The replay that credits them and the task close that waits for them share this rule.

use serde_json::Value;

/// When the daemon completed a call whose files it could not credit. The field is on the call's
/// stored shell entry and exists only then.
pub const COMPLETED_AT: &str = "completed_at";

/// The one log line for a call whose files no session gets credited with.
pub const UNCREDITED: &str = "Shell writes stay uncredited";

/// How long after its completion a call's files can be credited.
const CREDIT_SECONDS: f64 = 600.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShellCredit {
    /// The call runs, or its result has not been settled yet.
    Open,
    /// The call is completed and its files wait for their credit.
    Owed { completed_at: f64 },
    /// The time is over, or no usable time says that it is not.
    Ended,
}

impl ShellCredit {
    /// Reads a stored shell entry at `now`, in seconds since the epoch.
    pub fn of(entry: &Value, now: f64) -> Self {
        let Some(at) = entry.get(COMPLETED_AT) else {
            return Self::Open;
        };
        match at.as_f64() {
            Some(completed_at) if (0.0..CREDIT_SECONDS).contains(&(now - completed_at)) => {
                Self::Owed { completed_at }
            }
            _ => Self::Ended,
        }
    }

    /// Whether a stored entry may still credit files at `now`: its files wait for their credit, or
    /// it has no result yet and started within the same time.
    pub fn may_follow(entry: &Value, now: f64) -> bool {
        match Self::of(entry, now) {
            Self::Owed { .. } => true,
            Self::Open => entry
                .get("started_at")
                .and_then(Value::as_f64)
                .is_some_and(|started_at| (0.0..CREDIT_SECONDS).contains(&(now - started_at))),
            Self::Ended => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_usable_time_of_the_last_ten_minutes_keeps_a_credit_owed() {
        let now = 1_000_000.0;
        let of = |at: Value| ShellCredit::of(&json!({ COMPLETED_AT: at }), now);
        assert_eq!(
            ShellCredit::of(&json!({"started_at": 1.0}), now),
            ShellCredit::Open
        );
        for at in [now, now - 599.0] {
            assert_eq!(of(json!(at)), ShellCredit::Owed { completed_at: at });
        }
        for at in [
            json!(now - 600.0),
            json!(now + 1.0),
            json!("1"),
            Value::Null,
        ] {
            assert_eq!(of(at.clone()), ShellCredit::Ended, "{at}");
        }
    }
}
