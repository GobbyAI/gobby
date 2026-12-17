//! The native rate limiter keeps Python's token buckets
//! (`src/gobby/communications/rate_limiter.py:26-215`): a burst, a per-minute refill, a
//! platform backoff and a bounded wait. Every test runs on paused tokio time, so the clock
//! moves only when a test advances it or every task waits on a timer.

use std::time::Duration;

use gobby_comms::rate_limiter::{
    DEFAULT_BURST, DEFAULT_MAX_WAIT, DEFAULT_RATE_PER_MINUTE, LimitError, RateLimitWaitExceeded,
    TokenBucketRateLimiter,
};
use tokio::time::{Instant, advance};
use uuid::Uuid;

/// Take tokens until the bucket refuses one; how many it gave.
fn drain(limiter: &TokenBucketRateLimiter, channel: Uuid) -> usize {
    let mut taken = 0;
    while taken < 1_000 && limiter.check(channel) {
        taken += 1;
    }
    taken
}

#[test]
fn the_defaults_are_pythons() {
    assert_eq!(DEFAULT_RATE_PER_MINUTE, 30);
    assert_eq!(DEFAULT_BURST, 5);
    assert_eq!(DEFAULT_MAX_WAIT, Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_new_channel_starts_with_the_default_burst() {
    let limiter = TokenBucketRateLimiter::default();
    assert_eq!(drain(&limiter, Uuid::new_v4()), 5);
}

#[test]
fn limits_below_one_are_refused_with_pythons_messages() {
    let refused = [
        (
            TokenBucketRateLimiter::new(0, 5, DEFAULT_MAX_WAIT).err(),
            LimitError::Rate,
        ),
        (
            TokenBucketRateLimiter::new(30, 0, DEFAULT_MAX_WAIT).err(),
            LimitError::Burst,
        ),
        (
            TokenBucketRateLimiter::new(30, 5, Duration::ZERO).err(),
            LimitError::MaxWait,
        ),
    ];
    for (got, want) in refused {
        assert_eq!(got, Some(want));
    }
    assert_eq!(
        LimitError::Rate.to_string(),
        "rate must be greater than or equal to 1"
    );
    assert_eq!(
        LimitError::Burst.to_string(),
        "burst must be greater than or equal to 1"
    );
    assert_eq!(
        LimitError::MaxWait.to_string(),
        "max_wait_seconds must be greater than 0"
    );

    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    assert_eq!(
        limiter.configure_channel(channel, 0, 1),
        Err(LimitError::Rate)
    );
    assert_eq!(
        limiter.configure_channel(channel, 1, 0),
        Err(LimitError::Burst)
    );
}

/// At 30 a minute a token takes two seconds to accrue.
#[tokio::test(start_paused = true)]
async fn an_empty_bucket_refills_at_the_per_minute_rate() {
    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    assert_eq!(drain(&limiter, channel), 5);

    advance(Duration::from_secs(1)).await;
    assert!(!limiter.check(channel), "half a token is not a token");
    advance(Duration::from_secs(1)).await;
    assert!(limiter.check(channel));
    assert!(!limiter.check(channel));

    advance(Duration::from_secs(3_600)).await;
    assert_eq!(drain(&limiter, channel), 5, "a refill stops at the burst");
}

#[tokio::test(start_paused = true)]
async fn configuring_a_channel_cuts_its_tokens_to_the_new_burst() {
    let limiter = TokenBucketRateLimiter::default();
    let used = Uuid::new_v4();
    assert!(limiter.check(used));
    assert_eq!(limiter.configure_channel(used, 60, 2), Ok(()));
    assert_eq!(drain(&limiter, used), 2);
    advance(Duration::from_secs(1)).await;
    assert!(limiter.check(used), "60 a minute is one a second");

    let fresh = Uuid::new_v4();
    assert_eq!(limiter.configure_channel(fresh, 60, 3), Ok(()));
    assert_eq!(drain(&limiter, fresh), 3, "a new channel starts full");
}

#[tokio::test(start_paused = true)]
async fn a_backoff_refuses_tokens_and_a_longer_one_stands() {
    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    assert_eq!(limiter.backoff_remaining(channel), Duration::ZERO);

    limiter.set_backoff(channel, Duration::from_secs(10));
    limiter.set_backoff(channel, Duration::from_secs(5));
    assert_eq!(limiter.backoff_remaining(channel), Duration::from_secs(10));
    assert!(!limiter.check(channel), "no token during a backoff");

    advance(Duration::from_secs(4)).await;
    assert_eq!(limiter.backoff_remaining(channel), Duration::from_secs(6));
    advance(Duration::from_secs(6)).await;
    assert_eq!(limiter.backoff_remaining(channel), Duration::ZERO);
    assert_eq!(drain(&limiter, channel), 5, "the backoff took no token");

    let other = Uuid::new_v4();
    assert_eq!(limiter.backoff_remaining(other), Duration::ZERO);
    assert_eq!(
        drain(&limiter, other),
        5,
        "a backoff holds only its channel"
    );
}

#[tokio::test(start_paused = true)]
async fn wait_if_needed_sleeps_until_a_token_accrues() {
    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    let started = Instant::now();
    assert_eq!(limiter.wait_if_needed(channel).await, Ok(()));
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "a full bucket answers at once"
    );

    assert_eq!(drain(&limiter, channel), 4);
    let started = Instant::now();
    assert_eq!(limiter.wait_if_needed(channel).await, Ok(()));
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert!(!limiter.check(channel), "the wait took the token");
}

#[tokio::test(start_paused = true)]
async fn wait_if_needed_sits_out_a_backoff() {
    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    limiter.set_backoff(channel, Duration::from_secs(3));
    let started = Instant::now();
    assert_eq!(limiter.wait_if_needed(channel).await, Ok(()));
    assert_eq!(started.elapsed(), Duration::from_secs(3));
}

/// A wait longer than the maximum fails at once, naming the maximum and the channel as
/// Python's message does.
#[tokio::test(start_paused = true)]
async fn a_wait_past_the_maximum_fails_before_sleeping() {
    let limiter = TokenBucketRateLimiter::new(30, 1, Duration::from_secs(1))
        .unwrap_or_else(|error| panic!("valid limits: {error}"));
    let channel = Uuid::parse_str("6506e202-9d9c-4670-bf3d-f498ad56710a")
        .unwrap_or_else(|error| panic!("a literal uuid: {error}"));
    assert!(limiter.check(channel));

    let started = Instant::now();
    let refused = limiter.wait_if_needed(channel).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        refused,
        Err(RateLimitWaitExceeded {
            channel_id: channel,
            max_wait: Duration::from_secs(1),
        })
    );
    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err(
            "Rate limit wait exceeded 1s for channel '6506e202-9d9c-4670-bf3d-f498ad56710a'"
                .to_owned()
        )
    );

    advance(Duration::from_secs(10)).await;
    limiter.set_backoff(channel, Duration::from_secs(5));
    let started = Instant::now();
    assert!(
        limiter.wait_if_needed(channel).await.is_err(),
        "a backoff past the maximum fails too"
    );
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn reset_refills_and_remove_returns_the_channel_to_the_defaults() {
    let limiter = TokenBucketRateLimiter::default();
    let channel = Uuid::new_v4();
    assert_eq!(drain(&limiter, channel), 5);
    limiter.reset(channel);
    assert_eq!(drain(&limiter, channel), 5);

    assert_eq!(limiter.configure_channel(channel, 60, 1), Ok(()));
    assert_eq!(
        drain(&limiter, channel),
        0,
        "reconfiguring keeps the drained bucket's tokens"
    );
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        drain(&limiter, channel),
        1,
        "at 60 a minute one token accrues each second, up to the burst of 1"
    );
    limiter.remove_channel(channel);
    assert_eq!(
        drain(&limiter, channel),
        5,
        "removed, it starts again from the defaults"
    );
}

/// A backoff or maximum wait too long for the clock does not panic: it holds the channel
/// for the foreseeable future.
#[tokio::test(start_paused = true)]
async fn an_unbounded_backoff_or_wait_holds_without_overflow() {
    let limiter = TokenBucketRateLimiter::new(30, 1, Duration::MAX)
        .unwrap_or_else(|error| panic!("valid limits: {error}"));
    let channel = Uuid::new_v4();
    assert!(limiter.check(channel));
    let started = Instant::now();
    assert_eq!(limiter.wait_if_needed(channel).await, Ok(()));
    assert_eq!(started.elapsed(), Duration::from_secs(2));

    limiter.set_backoff(channel, Duration::MAX);
    assert!(!limiter.check(channel));
    assert!(limiter.backoff_remaining(channel) > Duration::from_secs(365 * 24 * 60 * 60));
}
