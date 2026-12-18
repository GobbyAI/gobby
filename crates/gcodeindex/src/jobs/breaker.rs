//! The projection sync circuit breaker: the port of `SyncCircuitBreaker`
//! (src/gobby/code_index/sync_breaker.py). It trips only on the transport-class failures
//! its caller records, and logs once per state change.

use std::sync::Arc;
use std::time::Duration;

/// A monotonic clock reading, as time since an arbitrary fixed start.
pub type Monotonic = Arc<dyn Fn() -> Duration + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

impl BreakerState {
    /// Python's enum value.
    pub fn as_str(self) -> &'static str {
        ""
    }
}

/// The breaker's configured limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerLimits {
    pub failure_threshold: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for BreakerLimits {
    /// Python's defaults: 5 failures, 30 s base backoff, 900 s cap.
    fn default() -> Self {
        Self {
            failure_threshold: 0,
            base_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        }
    }
}

/// CLOSED, then OPEN after the threshold of consecutive transport failures, then after
/// the backoff one HALF_OPEN probe: its success closes, its failure reopens with the
/// backoff doubled up to the cap.
pub struct SyncCircuitBreaker {
    name: String,
    probe_target: String,
    operation: String,
    limits: BreakerLimits,
    monotonic: Monotonic,
}

impl SyncCircuitBreaker {
    /// A closed breaker on the process's monotonic clock.
    pub fn new(name: &str, probe_target: &str, operation: &str, limits: BreakerLimits) -> Self {
        Self::with_clock(
            name,
            probe_target,
            operation,
            limits,
            Arc::new(|| Duration::ZERO),
        )
    }

    /// A closed breaker on the given clock.
    pub fn with_clock(
        name: &str,
        probe_target: &str,
        operation: &str,
        limits: BreakerLimits,
        monotonic: Monotonic,
    ) -> Self {
        Self {
            name: name.to_string(),
            probe_target: probe_target.to_string(),
            operation: operation.to_string(),
            limits,
            monotonic,
        }
    }

    /// Apply the latest configured limits without resetting the state.
    pub fn apply_limits(&mut self, limits: BreakerLimits) {
        self.limits = limits;
    }

    pub fn state(&self) -> BreakerState {
        BreakerState::Closed
    }

    /// Whether pending work should be fetched this pass: false while OPEN inside its
    /// backoff and while a HALF_OPEN probe is outstanding.
    pub fn pending_allowed(&self) -> bool {
        true
    }

    /// The delay before another caller may attempt a half-open probe.
    pub fn retry_after(&self) -> Duration {
        Duration::ZERO
    }

    /// The per-item gate. An elapsed OPEN backoff turns HALF_OPEN and admits one probe.
    pub fn should_attempt(&mut self) -> bool {
        true
    }

    pub fn record_success(&mut self) {}

    /// Release a half-open probe without counting an unrelated error as success.
    pub fn record_inconclusive(&mut self) {}

    /// Record one transport-class failure.
    pub fn record_failure(&mut self) {}
}
