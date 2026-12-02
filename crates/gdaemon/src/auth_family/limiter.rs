//! The failed-login limiter that login and `keys/bootstrap` share, and the client key it
//! counts under: the observed peer, or a Tailscale login relayed by a loopback proxy.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, Response};

use crate::ui_serving::config::UiSettings;

/// Failures inside one window that set the lock.
pub const MAX_FAILED_LOGINS: u32 = 5;
/// How long a failure keeps the count alive, measured from the latest failure.
pub const FAILED_LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long the lock lasts once set.
pub const LOGIN_LOCKOUT: Duration = Duration::from_secs(60);
/// The most clients tracked; the least recently touched is dropped past it.
pub const MAX_TRACKED_CLIENTS: usize = 1024;
/// The identity header Tailscale Serve sets on the requests it relays.
pub const TAILSCALE_LOGIN_HEADER: &str = "tailscale-user-login";

/// The monotonic clock the limiter reads.
pub trait MonotonicClock: Send + Sync {
    fn now(&self) -> Instant;
}

/// `Instant::now`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl MonotonicClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Failed-login tracking per client key.
pub struct LoginLimiter<C = SystemClock> {
    clock: C,
}

impl LoginLimiter<SystemClock> {
    pub fn new() -> Self {
        Self::with_clock(SystemClock)
    }
}

impl Default for LoginLimiter<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: MonotonicClock> LoginLimiter<C> {
    pub fn with_clock(clock: C) -> Self {
        Self { clock }
    }

    /// The whole seconds a locked client still waits, rounded up, or `None` when it may
    /// proceed.
    pub fn retry_after(&self, _client_id: &str) -> Option<u64> {
        let _now = self.clock.now();
        unimplemented!("retry_after")
    }

    /// Count one failed attempt for the client.
    pub fn record_failure(&self, _client_id: &str) {
        let _now = self.clock.now();
        unimplemented!("record_failure")
    }

    /// Forget the client, lock included.
    pub fn reset(&self, _client_id: &str) {
        unimplemented!("reset")
    }
}

/// The configuration the client key reads: the UI settings of the active epoch and
/// bootstrap's `bind_host`.
#[derive(Clone, Copy, Debug)]
pub struct KeyConfig<'a> {
    pub settings: &'a UiSettings,
    pub bind_host: &'a str,
}

/// The key a request's failures count under.
pub fn login_client_key(
    _peer: Option<IpAddr>,
    _headers: &HeaderMap,
    _config: Option<KeyConfig<'_>>,
) -> String {
    unimplemented!("login_client_key")
}

/// A Tailscale login as the key hashes it: stripped of Python's whitespace, then
/// casefolded.
pub fn normalize_tailscale_login(_login: &str) -> String {
    unimplemented!("normalize_tailscale_login")
}

/// The 429 a locked client receives.
pub fn lockout_response(_retry_after: u64) -> Response<Body> {
    unimplemented!("lockout_response")
}
