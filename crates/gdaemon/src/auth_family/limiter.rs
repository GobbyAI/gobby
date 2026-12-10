//! The failed-login limiter that login and `keys/bootstrap` share, and the client key it
//! counts under: the observed peer, or a Tailscale login relayed by a loopback proxy.
//!
//! A port of `LoginRateLimiter` and `_login_client_id` (`src/gobby/servers/routes/auth.py:31-121`).

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use sha2::{Digest, Sha256};

use crate::casefold::casefold;
use crate::ui_serving::config::{UiExposureMode, UiSettings, is_loopback_bind_host, lan_dev_ui};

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

/// The 429 body, byte for byte as Python's `JSONResponse` renders it
/// (`src/gobby/servers/routes/auth.py:124-129`).
const LOCKOUT_BODY: &[u8] = br#"{"ok":false,"error":"Too many failed login attempts"}"#;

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

/// One client's failures (`_FailedLoginState`, `src/gobby/servers/routes/auth.py:38-42`).
/// `locked_until` is `None` where Python stores `0`.
#[derive(Clone, Copy, Debug)]
struct FailedLoginState {
    attempts: u32,
    expires_at: Instant,
    locked_until: Option<Instant>,
}

/// Python's `OrderedDict`: entries by key, and their order from least to most recently
/// touched as an ascending sequence number.
#[derive(Default)]
struct Clients {
    entries: HashMap<String, (FailedLoginState, u64)>,
    order: BTreeMap<u64, String>,
    next_seq: u64,
}

impl Clients {
    fn get(&self, client_id: &str) -> Option<FailedLoginState> {
        self.entries.get(client_id).map(|(state, _)| *state)
    }

    /// Insert or replace the entry and move it to the end (`move_to_end`).
    fn put_last(&mut self, client_id: &str, state: FailedLoginState) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if let Some((_, old)) = self.entries.insert(client_id.to_owned(), (state, seq)) {
            self.order.remove(&old);
        }
        self.order.insert(seq, client_id.to_owned());
    }

    /// Move an existing entry to the end, keeping its state.
    fn touch(&mut self, client_id: &str) {
        if let Some(state) = self.get(client_id) {
            self.put_last(client_id, state);
        }
    }

    fn remove(&mut self, client_id: &str) {
        if let Some((_, seq)) = self.entries.remove(client_id) {
            self.order.remove(&seq);
        }
    }

    /// Drop the least recently touched entry (`popitem(last=False)`).
    fn pop_oldest(&mut self) {
        if let Some((_, client_id)) = self.order.pop_first() {
            self.entries.remove(&client_id);
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Failed-login tracking per client key.
pub struct LoginLimiter<C = SystemClock> {
    clock: C,
    clients: Mutex<Clients>,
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
        Self {
            clock,
            clients: Mutex::new(Clients::default()),
        }
    }

    /// The whole seconds a locked client still waits, rounded up, or `None` when it may
    /// proceed. A locked read touches the entry; a read past the lock, or past the
    /// window, deletes it; an unlocked read inside the window leaves it as it is
    /// (`src/gobby/servers/routes/auth.py:53-64`).
    pub fn retry_after(&self, client_id: &str) -> Option<u64> {
        let now = self.clock.now();
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let state = clients.get(client_id)?;
        if let Some(locked_until) = state.locked_until.filter(|until| *until > now) {
            clients.touch(client_id);
            return Some(ceil_seconds(locked_until - now));
        }
        if state.locked_until.is_some() || state.expires_at <= now {
            clients.remove(client_id);
        }
        None
    }

    /// Count one failed attempt for the client, then drop the least recently touched
    /// clients past the cap whatever their lock (`src/gobby/servers/routes/auth.py:66-79`).
    pub fn record_failure(&self, client_id: &str) {
        let now = self.clock.now();
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let attempts = match clients.get(client_id) {
            Some(prior) if prior.expires_at > now => prior.attempts.saturating_add(1),
            _ => 1,
        };
        let locked_until = (attempts >= MAX_FAILED_LOGINS).then(|| now + LOGIN_LOCKOUT);
        clients.put_last(
            client_id,
            FailedLoginState {
                attempts,
                expires_at: now + FAILED_LOGIN_WINDOW,
                locked_until,
            },
        );
        while clients.len() > MAX_TRACKED_CLIENTS {
            clients.pop_oldest();
        }
    }

    /// Forget the client, lock included (`src/gobby/servers/routes/auth.py:81-83`).
    pub fn reset(&self, client_id: &str) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(client_id);
    }
}

/// `math.ceil` of a non-negative duration in seconds.
fn ceil_seconds(remaining: Duration) -> u64 {
    remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
}

/// The configuration the client key reads: the UI settings of the active epoch and
/// bootstrap's `bind_host`.
#[derive(Clone, Copy, Debug)]
pub struct KeyConfig<'a> {
    pub settings: &'a UiSettings,
    pub bind_host: &'a str,
}

/// The key a request's failures count under (`src/gobby/servers/routes/auth.py:99-121`).
///
/// The peer is rendered as the front door forwards it to Python, where it becomes
/// `request.client.host`. The Tailscale login keys the request only with tailnet
/// exposure, a loopback peer, a non-empty header and no LAN dev UI.
pub fn login_client_key(
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    config: Option<KeyConfig<'_>>,
) -> String {
    let peer = peer.map_or_else(|| "unknown".to_owned(), |ip| ip.to_canonical().to_string());
    // Starlette decodes header bytes as latin-1, and `Headers.get` returns the first value.
    let tailscale_login = headers.get(TAILSCALE_LOGIN_HEADER).map(|value| {
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>()
    });
    if let (Some(config), Some(login)) = (config, tailscale_login)
        && config.settings.exposure == UiExposureMode::Tailnet
        && is_loopback_bind_host(&peer)
        && !login.is_empty()
        && !lan_dev_ui(config.settings, config.bind_host)
    {
        let digest = Sha256::digest(normalize_tailscale_login(&login).as_bytes());
        return format!("tailscale:{digest:x}");
    }
    format!("peer:{peer}")
}

/// A Tailscale login as the key hashes it: stripped of Python's whitespace, then
/// casefolded (`str.strip().casefold()`, `src/gobby/servers/routes/auth.py:119`).
pub fn normalize_tailscale_login(login: &str) -> String {
    casefold(login.trim_matches(py_isspace))
}

/// Python's `str.isspace`: Unicode whitespace plus the separators U+001C to U+001F.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The 429 a locked client receives (`login_lockout_response`,
/// `src/gobby/servers/routes/auth.py:124-129`).
pub fn lockout_response(retry_after: u64) -> Response<Body> {
    let mut response = Response::new(Body::from(LOCKOUT_BODY));
    *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(RETRY_AFTER, HeaderValue::from(retry_after));
    response
}
