//! The projection sync circuit breaker: the port of `SyncCircuitBreaker`
//! (src/gobby/code_index/sync_breaker.py). It trips only on the transport-class failures
//! its caller records, and logs once per state change.

use std::sync::Arc;
use std::time::{Duration, Instant};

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
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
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
            failure_threshold: 5,
            base_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(900),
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
    state: BreakerState,
    consecutive_failures: u32,
    current_backoff: Duration,
    open_until: Duration,
}

impl SyncCircuitBreaker {
    /// A closed breaker on the process's monotonic clock.
    pub fn new(name: &str, probe_target: &str, operation: &str, limits: BreakerLimits) -> Self {
        let start = Instant::now();
        Self::with_clock(
            name,
            probe_target,
            operation,
            limits,
            Arc::new(move || start.elapsed()),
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
            state: BreakerState::Closed,
            consecutive_failures: 0,
            current_backoff: limits.base_backoff,
            open_until: Duration::ZERO,
        }
    }

    /// Apply the latest configured limits without resetting the state.
    pub fn apply_limits(&mut self, limits: BreakerLimits) {
        self.limits = limits;
        self.current_backoff = self
            .current_backoff
            .max(limits.base_backoff)
            .min(limits.max_backoff);
    }

    pub fn state(&self) -> BreakerState {
        self.state
    }

    /// Whether pending work should be fetched this pass: false while OPEN inside its
    /// backoff and while a HALF_OPEN probe is outstanding.
    pub fn pending_allowed(&self) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open => self.now() >= self.open_until,
            BreakerState::HalfOpen => false,
        }
    }

    /// The delay before another caller may attempt a half-open probe.
    pub fn retry_after(&self) -> Duration {
        match self.state {
            BreakerState::Open => self.open_until.saturating_sub(self.now()),
            BreakerState::HalfOpen => self.current_backoff,
            BreakerState::Closed => Duration::ZERO,
        }
    }

    /// The per-item gate. An elapsed OPEN backoff turns HALF_OPEN and admits one probe.
    pub fn should_attempt(&mut self) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open if self.now() >= self.open_until => {
                self.state = BreakerState::HalfOpen;
                log::info!(
                    "{} breaker half-open: probing {} with one file",
                    self.name,
                    self.probe_target
                );
                true
            }
            _ => false,
        }
    }

    pub fn record_success(&mut self) {
        if self.state != BreakerState::Closed {
            log::info!(
                "{} breaker closed: {} recovered",
                self.name,
                self.probe_target
            );
        }
        self.state = BreakerState::Closed;
        self.consecutive_failures = 0;
        self.current_backoff = self.limits.base_backoff;
    }

    /// Release a half-open probe without counting an unrelated error as success.
    pub fn record_inconclusive(&mut self) {
        if self.state != BreakerState::HalfOpen {
            return;
        }
        self.state = BreakerState::Open;
        self.open_until = self.now() + self.current_backoff;
        log::info!(
            "{} breaker probe inconclusive: retrying {} in {:.0}s",
            self.name,
            self.probe_target,
            self.current_backoff.as_secs_f64()
        );
    }

    /// Record one transport-class failure.
    pub fn record_failure(&mut self) {
        match self.state {
            BreakerState::HalfOpen => {
                self.current_backoff = self
                    .current_backoff
                    .saturating_mul(2)
                    .min(self.limits.max_backoff);
                self.open(true);
            }
            BreakerState::Open => {}
            BreakerState::Closed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= self.limits.failure_threshold {
                    self.open(false);
                }
            }
        }
    }

    fn open(&mut self, probe_failed: bool) {
        self.state = BreakerState::Open;
        self.open_until = self.now() + self.current_backoff;
        let reason = if probe_failed {
            "probe failed".to_string()
        } else {
            format!(
                "{} consecutive transport failures",
                self.consecutive_failures
            )
        };
        tracing::warn!(
            "{} breaker open ({reason}): pausing {} for {:.0}s",
            self.name,
            self.operation,
            self.current_backoff.as_secs_f64()
        );
    }

    fn now(&self) -> Duration {
        (self.monotonic)()
    }
}
