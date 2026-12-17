//! Per-channel token-bucket rate limiting with a platform-imposed backoff. It ports
//! Python's `TokenBucketRateLimiter` (`src/gobby/communications/rate_limiter.py:26-215`):
//! in memory, for the one daemon.
//!
//! Python's manager sends every message until COMMS-2 activates, so nothing calls it yet.

use std::time::Duration;

use uuid::Uuid;

/// Tokens a channel gains each minute unless configured (`rate_limiter.py:35`).
pub const DEFAULT_RATE_PER_MINUTE: u32 = 30;
/// The most tokens a channel holds unless configured (`rate_limiter.py:36`).
pub const DEFAULT_BURST: u32 = 5;
/// The longest [`TokenBucketRateLimiter::wait_if_needed`] waits (`rate_limiter.py:37`).
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(60);

/// A limit Python refuses with `ValueError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("rate must be greater than or equal to 1")]
    Rate,
    #[error("burst must be greater than or equal to 1")]
    Burst,
    #[error("max_wait_seconds must be greater than 0")]
    MaxWait,
}

/// A token would take longer than the limiter's maximum wait (Python's
/// `RateLimitWaitExceeded`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Rate limit wait exceeded {}s for channel '{channel_id}'", .max_wait.as_secs_f64())]
pub struct RateLimitWaitExceeded {
    pub channel_id: Uuid,
    pub max_wait: Duration,
}

/// Token buckets keyed by channel id (RED skeleton: holds no bucket).
#[derive(Default)]
pub struct TokenBucketRateLimiter {}

impl TokenBucketRateLimiter {
    /// A limiter (RED skeleton: validates nothing).
    pub fn new(
        _rate_per_minute: u32,
        _burst: u32,
        _max_wait: Duration,
    ) -> Result<Self, LimitError> {
        Ok(Self {})
    }

    /// Hold the channel back (RED skeleton).
    pub fn set_backoff(&self, _channel_id: Uuid, _duration: Duration) {}

    /// How long the channel's backoff still runs (RED skeleton: none).
    pub fn backoff_remaining(&self, _channel_id: Uuid) -> Duration {
        Duration::ZERO
    }

    /// Give the channel its own rate and burst (RED skeleton).
    pub fn configure_channel(
        &self,
        _channel_id: Uuid,
        _rate_per_minute: u32,
        _burst: u32,
    ) -> Result<(), LimitError> {
        Ok(())
    }

    /// Take a token if one is available now (RED skeleton: never).
    pub fn check(&self, _channel_id: Uuid) -> bool {
        false
    }

    /// Wait for a token (RED skeleton: answers at once).
    pub async fn wait_if_needed(&self, _channel_id: Uuid) -> Result<(), RateLimitWaitExceeded> {
        Ok(())
    }

    /// Refill the channel's bucket (RED skeleton).
    pub fn reset(&self, _channel_id: Uuid) {}

    /// Drop the channel's bucket (RED skeleton).
    pub fn remove_channel(&self, _channel_id: Uuid) {}
}
