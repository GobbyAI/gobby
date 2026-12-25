//! Restart-scoped timing shared by native hook startup and config saves.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::exact_key_default;

pub const BUDGET_KEY: &str = "hooks.hook_inbox_barrier_budget_seconds";
pub const HARD_LIMIT_KEY: &str = "hooks.hook_inbox_barrier_hard_limit_seconds";
pub const POLL_KEY: &str = "hooks.hook_inbox_barrier_poll_ms";
pub const AUDIT_INNER_KEY: &str = "logging.allow_audit_shutdown_timeout_seconds";
pub const AUDIT_MARGIN_KEY: &str = "logging.allow_audit_drain_margin_seconds";
pub const DEFAULT_AUDIT_INNER: Duration = Duration::from_secs(2);

const ORDERING_ERROR: &str = "The values must satisfy hooks.hook_inbox_barrier_poll_ms / 1000 <= \
    hooks.hook_inbox_barrier_budget_seconds <= hooks.hook_inbox_barrier_hard_limit_seconds. \
    For example, save 50, 5 and 60 respectively, then restart.";

#[derive(Clone, Copy, Debug)]
pub struct BarrierTiming {
    pub budget: Duration,
    pub hard_limit: Duration,
    pub poll: Duration,
}

impl BarrierTiming {
    pub fn resolve(value: impl Fn(&str) -> Option<Value>) -> Result<Self, String> {
        let setting = |key| value(key).or_else(|| exact_key_default(key).cloned());
        let seconds = |key| {
            setting(key)
                .and_then(|value| value.as_f64())
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .filter(|duration| {
                    !duration.is_zero() && Instant::now().checked_add(*duration).is_some()
                })
                .ok_or_else(|| {
                    format!("{key} must be a positive, supported duration. {ORDERING_ERROR}")
                })
        };
        let budget = seconds(BUDGET_KEY)?;
        let hard_limit = seconds(HARD_LIMIT_KEY)?;
        let poll = setting(POLL_KEY)
            .and_then(|value| value.as_u64())
            .filter(|&millis| millis > 0)
            .map(Duration::from_millis)
            .ok_or_else(|| format!("{POLL_KEY} must be a positive integer. {ORDERING_ERROR}"))?;
        if poll > budget || budget > hard_limit {
            return Err(ORDERING_ERROR.to_owned());
        }
        Ok(Self {
            budget,
            hard_limit,
            poll,
        })
    }
}

pub fn audit_inner_timeout(value: Option<&Value>) -> Duration {
    value
        .and_then(Value::as_f64)
        .filter(|seconds| *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .unwrap_or(DEFAULT_AUDIT_INNER)
}

pub fn audit_drain_bound(inner: Duration, margin: Option<&Value>) -> Result<Duration, String> {
    margin
        .or_else(|| exact_key_default(AUDIT_MARGIN_KEY))
        .and_then(Value::as_u64)
        .and_then(|seconds| inner.checked_add(Duration::from_secs(seconds)))
        .filter(|bound| Instant::now().checked_add(*bound).is_some())
        .ok_or_else(|| format!("{AUDIT_MARGIN_KEY} must be a nonnegative integer whose sum with \
            logging.allow_audit_shutdown_timeout_seconds is a supported duration. Try saving 3, then restart."))
}
