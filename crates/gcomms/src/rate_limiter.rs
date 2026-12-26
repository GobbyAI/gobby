//! Per-channel token-bucket rate limiting with a platform-imposed backoff. It ports
//! Python's `TokenBucketRateLimiter` (`src/gobby/communications/rate_limiter.py:26-215`):
//! in memory, for the one daemon.
//!
//! Python's manager sends every message until COMMS-2 activates, so nothing calls it yet.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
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

struct Bucket {
    tokens: f64,
    last_refill: Instant,
    /// Tokens per second.
    rate: f64,
    burst: u32,
}

impl Bucket {
    fn full(rate_per_minute: u32, burst: u32) -> Self {
        Self {
            tokens: f64::from(burst),
            last_refill: Instant::now(),
            rate: f64::from(rate_per_minute) / 60.0,
            burst,
        }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.rate).min(f64::from(self.burst));
            self.last_refill = now;
        }
    }

    /// Take a token after refilling; otherwise the wait until one accrues.
    fn take(&mut self) -> Result<(), Duration> {
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(());
        }
        Err(Duration::from_secs_f64((1.0 - self.tokens) / self.rate))
    }
}

#[derive(Default)]
struct Limits {
    buckets: HashMap<Uuid, Bucket>,
    /// When each channel's backoff ends.
    backoffs: HashMap<Uuid, Instant>,
}

/// Token buckets keyed by channel id.
pub struct TokenBucketRateLimiter {
    rate_per_minute: u32,
    burst: u32,
    max_wait: Duration,
    limits: Mutex<Limits>,
}

impl Default for TokenBucketRateLimiter {
    fn default() -> Self {
        Self {
            rate_per_minute: DEFAULT_RATE_PER_MINUTE,
            burst: DEFAULT_BURST,
            max_wait: DEFAULT_MAX_WAIT,
            limits: Mutex::default(),
        }
    }
}

/// `duration` after `now`, or a century after it when the sum would overflow the clock.
fn later(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration)
        .unwrap_or_else(|| now + Duration::from_secs(100 * 365 * 24 * 60 * 60))
}

fn validate(rate_per_minute: u32, burst: u32) -> Result<(), LimitError> {
    if rate_per_minute < 1 {
        return Err(LimitError::Rate);
    }
    if burst < 1 {
        return Err(LimitError::Burst);
    }
    Ok(())
}

impl TokenBucketRateLimiter {
    /// A limiter whose channels gain `rate_per_minute` tokens a minute up to `burst`.
    pub fn new(rate_per_minute: u32, burst: u32, max_wait: Duration) -> Result<Self, LimitError> {
        validate(rate_per_minute, burst)?;
        if max_wait.is_zero() {
            return Err(LimitError::MaxWait);
        }
        Ok(Self {
            rate_per_minute,
            burst,
            max_wait,
            limits: Mutex::default(),
        })
    }

    fn limits(&self) -> MutexGuard<'_, Limits> {
        self.limits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bucket<'a>(&self, limits: &'a mut Limits, channel_id: Uuid) -> &'a mut Bucket {
        limits
            .buckets
            .entry(channel_id)
            .or_insert_with(|| Bucket::full(self.rate_per_minute, self.burst))
    }

    /// Hold the channel back for `duration`. A longer backoff already set stands. Expired
    /// backoffs are dropped so the map stays bounded.
    pub fn set_backoff(&self, channel_id: Uuid, duration: Duration) {
        let now = Instant::now();
        let mut limits = self.limits();
        limits.backoffs.retain(|_, expiry| *expiry > now);
        let expiry = later(now, duration);
        let until = limits.backoffs.entry(channel_id).or_insert(expiry);
        *until = (*until).max(expiry);
    }

    /// How long the channel's backoff still runs.
    pub fn backoff_remaining(&self, channel_id: Uuid) -> Duration {
        self.limits()
            .backoffs
            .get(&channel_id)
            .map_or(Duration::ZERO, |expiry| {
                expiry.saturating_duration_since(Instant::now())
            })
    }

    /// Give the channel its own rate and burst. A configured channel keeps its tokens, cut
    /// to the new burst; a new one starts full.
    pub fn configure_channel(
        &self,
        channel_id: Uuid,
        rate_per_minute: u32,
        burst: u32,
    ) -> Result<(), LimitError> {
        validate(rate_per_minute, burst)?;
        let mut limits = self.limits();
        let bucket = limits
            .buckets
            .entry(channel_id)
            .or_insert_with(|| Bucket::full(rate_per_minute, burst));
        bucket.rate = f64::from(rate_per_minute) / 60.0;
        bucket.burst = burst;
        bucket.tokens = bucket.tokens.min(f64::from(burst));
        Ok(())
    }

    /// Take a token if one is available now. A channel in backoff gets none.
    pub fn check(&self, channel_id: Uuid) -> bool {
        let mut limits = self.limits();
        if limits
            .backoffs
            .get(&channel_id)
            .is_some_and(|expiry| Instant::now() < *expiry)
        {
            return false;
        }
        self.bucket(&mut limits, channel_id).take().is_ok()
    }

    /// Wait for the channel's backoff to end and a token to accrue, then take it. A wait
    /// that would end past the maximum fails before sleeping.
    pub async fn wait_if_needed(&self, channel_id: Uuid) -> Result<(), RateLimitWaitExceeded> {
        let deadline = later(Instant::now(), self.max_wait);
        loop {
            let wait = {
                let mut limits = self.limits();
                let now = Instant::now();
                match limits.backoffs.get(&channel_id).copied() {
                    Some(expiry) if now < expiry => expiry - now,
                    _ => match self.bucket(&mut limits, channel_id).take() {
                        Ok(()) => return Ok(()),
                        Err(wait) => wait,
                    },
                }
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || wait > remaining {
                return Err(RateLimitWaitExceeded {
                    channel_id,
                    max_wait: self.max_wait,
                });
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Refill the channel's bucket.
    pub fn reset(&self, channel_id: Uuid) {
        if let Some(bucket) = self.limits().buckets.get_mut(&channel_id) {
            bucket.tokens = f64::from(bucket.burst);
            bucket.last_refill = Instant::now();
        }
    }

    /// Drop the channel's bucket; its next use starts from the defaults. A backoff stays.
    pub fn remove_channel(&self, channel_id: Uuid) {
        self.limits().buckets.remove(&channel_id);
    }

    /// Forget both the bucket and a platform hold when a channel is deactivated.
    pub(crate) fn forget_channel(&self, channel_id: Uuid) {
        let mut limits = self.limits();
        limits.buckets.remove(&channel_id);
        limits.backoffs.remove(&channel_id);
    }
}
