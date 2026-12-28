//! Active configuration for the native landing worktree scan.

use std::time::Duration;

use serde_json::Value;

/// Owner of periodic checkout expiry for this generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckoutExpiryOwner {
    Python,
    Native,
}

impl CheckoutExpiryOwner {
    pub const fn current() -> Self {
        // Switch this together with the periodic checkout expiry cut prerequisites.
        Self::Python
    }
}

pub const ROWS_KEY: &str = "gobby-tasks.landing_worktree_scan_rows";
pub const TIME_KEY: &str = "gobby-tasks.landing_worktree_scan_millis";

pub fn rows(value: Option<&Value>) -> i64 {
    value
        .and_then(Value::as_i64)
        .filter(|count| (1..=1024).contains(count))
        .unwrap_or(256)
}

pub fn time(value: Option<&Value>) -> Duration {
    Duration::from_millis(
        value
            .and_then(Value::as_u64)
            .filter(|millis| (1..=30_000).contains(millis))
            .unwrap_or(15_000),
    )
}
