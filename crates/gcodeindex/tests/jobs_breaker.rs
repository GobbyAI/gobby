//! The projection sync circuit breaker, against Python's `SyncCircuitBreaker`
//! (src/gobby/code_index/sync_breaker.py).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_codeindex::jobs::breaker::{BreakerLimits, BreakerState, SyncCircuitBreaker};

const BASE: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
struct Clock(Arc<Mutex<Duration>>);

impl Clock {
    fn advance(&self, by: Duration) {
        *self.0.lock().expect("clock lock") += by;
    }
}

fn limits(failure_threshold: u32, max_backoff: Duration) -> BreakerLimits {
    BreakerLimits {
        failure_threshold,
        base_backoff: BASE,
        max_backoff,
    }
}

fn breaker(limits: BreakerLimits) -> (SyncCircuitBreaker, Clock) {
    let clock = Clock::default();
    let reading = clock.clone();
    let breaker = SyncCircuitBreaker::with_clock(
        "projection",
        "one file",
        "projection sync",
        limits,
        Arc::new(move || *reading.0.lock().expect("clock lock")),
    );
    (breaker, clock)
}

/// A breaker opened by its threshold of failures, at clock zero.
fn opened(limits: BreakerLimits) -> (SyncCircuitBreaker, Clock) {
    let (mut breaker, clock) = breaker(limits);
    for _ in 0..limits.failure_threshold {
        breaker.record_failure();
    }
    assert_eq!(breaker.state(), BreakerState::Open);
    (breaker, clock)
}

/// Let the open backoff run out and take the one half-open probe.
fn probe(breaker: &mut SyncCircuitBreaker, clock: &Clock) {
    clock.advance(breaker.retry_after());
    assert!(breaker.should_attempt());
    assert_eq!(breaker.state(), BreakerState::HalfOpen);
}

#[test]
fn defaults_and_state_names_match_python() {
    assert_eq!(
        BreakerLimits::default(),
        BreakerLimits {
            failure_threshold: 5,
            base_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(900),
        }
    );
    assert_eq!(BreakerState::Closed.as_str(), "closed");
    assert_eq!(BreakerState::Open.as_str(), "open");
    assert_eq!(BreakerState::HalfOpen.as_str(), "half_open");
}

#[test]
fn opens_after_the_threshold_of_consecutive_failures() {
    let (mut breaker, _clock) = breaker(limits(3, Duration::from_secs(900)));

    breaker.record_failure();
    breaker.record_failure();
    assert_eq!(breaker.state(), BreakerState::Closed);
    assert!(breaker.pending_allowed());
    assert_eq!(breaker.retry_after(), Duration::ZERO);
    breaker.record_failure();

    assert_eq!(breaker.state(), BreakerState::Open);
    assert!(!breaker.pending_allowed());
    assert!(!breaker.should_attempt());
    assert_eq!(breaker.retry_after(), BASE);
}

#[test]
fn a_success_resets_the_consecutive_count() {
    let (mut breaker, _clock) = breaker(limits(3, Duration::from_secs(900)));

    breaker.record_failure();
    breaker.record_failure();
    breaker.record_success();
    breaker.record_failure();
    breaker.record_failure();

    assert_eq!(breaker.state(), BreakerState::Closed);
    breaker.record_failure();
    assert_eq!(breaker.state(), BreakerState::Open);
}

#[test]
fn retry_after_counts_down_and_failures_while_open_are_ignored() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(900)));

    clock.advance(Duration::from_secs(10));
    breaker.record_failure();

    assert_eq!(breaker.state(), BreakerState::Open);
    assert_eq!(breaker.retry_after(), Duration::from_secs(20));
    clock.advance(Duration::from_secs(25));
    assert_eq!(breaker.retry_after(), Duration::ZERO);
    assert!(breaker.pending_allowed());
}

#[test]
fn an_elapsed_backoff_admits_exactly_one_probe() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(900)));

    clock.advance(BASE);
    assert!(breaker.pending_allowed());
    assert!(breaker.should_attempt());

    assert_eq!(breaker.state(), BreakerState::HalfOpen);
    assert!(!breaker.pending_allowed());
    assert!(!breaker.should_attempt());
    assert_eq!(breaker.retry_after(), BASE);
}

#[test]
fn a_failed_probe_reopens_with_the_backoff_doubled_up_to_the_cap() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(100)));

    probe(&mut breaker, &clock);
    breaker.record_failure();
    assert_eq!(breaker.state(), BreakerState::Open);
    assert_eq!(breaker.retry_after(), Duration::from_secs(60));
    probe(&mut breaker, &clock);
    breaker.record_failure();
    assert_eq!(breaker.retry_after(), Duration::from_secs(100));
    probe(&mut breaker, &clock);
    breaker.record_failure();

    assert_eq!(breaker.retry_after(), Duration::from_secs(100));
}

#[test]
fn a_successful_probe_closes_and_resets_the_backoff() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(900)));
    probe(&mut breaker, &clock);
    breaker.record_failure();

    probe(&mut breaker, &clock);
    breaker.record_success();

    assert_eq!(breaker.state(), BreakerState::Closed);
    assert!(breaker.should_attempt());
    breaker.record_failure();
    assert_eq!(breaker.state(), BreakerState::Closed, "the count restarted");
    breaker.record_failure();
    assert_eq!(breaker.retry_after(), BASE);
}

#[test]
fn an_inconclusive_probe_reopens_with_the_same_backoff() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(900)));
    probe(&mut breaker, &clock);

    breaker.record_inconclusive();

    assert_eq!(breaker.state(), BreakerState::Open);
    assert_eq!(breaker.retry_after(), BASE);
}

#[test]
fn inconclusive_outside_a_probe_changes_nothing() {
    let (mut breaker, _clock) = breaker(limits(2, Duration::from_secs(900)));
    breaker.record_failure();

    breaker.record_inconclusive();

    assert_eq!(breaker.state(), BreakerState::Closed);
    breaker.record_failure();
    assert_eq!(breaker.state(), BreakerState::Open, "the count survived");
}

#[test]
fn apply_limits_keeps_the_state_and_clamps_the_current_backoff() {
    let (mut breaker, clock) = opened(limits(2, Duration::from_secs(900)));

    breaker.apply_limits(BreakerLimits {
        failure_threshold: 5,
        base_backoff: Duration::from_secs(90),
        max_backoff: Duration::from_secs(120),
    });

    assert_eq!(breaker.state(), BreakerState::Open);
    assert_eq!(breaker.retry_after(), BASE, "the open deadline stands");
    probe(&mut breaker, &clock);
    breaker.record_inconclusive();
    assert_eq!(breaker.retry_after(), Duration::from_secs(90));
    probe(&mut breaker, &clock);
    breaker.record_failure();
    assert_eq!(breaker.retry_after(), Duration::from_secs(120));
}
