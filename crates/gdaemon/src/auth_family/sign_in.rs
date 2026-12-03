//! `POST /api/auth/sign-in-link`: mint a short-lived, one-use loopback browser sign-in link for
//! a verified operator or managed caller.
//!
//! A port of `mint` (`src/gobby/servers/routes/browser_sign_in.py:121-165`). The request must
//! come from a loopback peer to a loopback origin, then the principal is resolved from the
//! stamped key, a managed bearer or break-glass, in that order. Cookies are never read. Pending
//! links are keyed by the token's hash and live in this process alone: a restart drops them.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;

use super::limiter::{MonotonicClock, SystemClock};
use crate::front_door::auth::KeyIdentity;

/// How a link's principal was verified (`_Principal.source`,
/// `src/gobby/servers/routes/browser_sign_in.py:74-99`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalSource {
    /// `operator`: the API key the front door stamped.
    Operator,
    /// `managed`: a live managed capability whose machine has an owner.
    Managed,
    /// `operator-local`: break-glass on this daemon's own machine.
    OperatorLocal,
}

/// `_Principal` (`src/gobby/servers/routes/browser_sign_in.py:39-45`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub user_id: String,
    pub source: PrincipalSource,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub key_id: Option<String>,
}

/// `_Pending` (`src/gobby/servers/routes/browser_sign_in.py:48-54`). It can hold a managed
/// caller's bearer, so it has no `Debug`.
#[derive(Clone)]
pub struct PendingLink {
    pub principal: Principal,
    /// The exact `scheme://netloc` the link was minted on.
    pub origin: String,
    /// When the link expires, on the links' monotonic clock.
    pub deadline: Instant,
    /// The headers that verified a managed caller, to verify it again when the link is consumed.
    /// `None` for an operator's link.
    pub managed_headers: Option<HeaderMap>,
}

/// The links minted and not yet consumed, by the SHA-256 hex of their token.
pub struct SignInLinks<C = SystemClock> {
    clock: C,
    pending: Mutex<HashMap<String, PendingLink>>,
}

impl<C: MonotonicClock> SignInLinks<C> {
    /// No pending links, expiring on `clock`.
    pub fn with_clock(clock: C) -> Self {
        Self {
            clock,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// A copy of the link stored under `token_hash`, whether or not it has expired.
    pub fn get(&self, token_hash: &str) -> Option<PendingLink> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(token_hash)
            .cloned()
    }
}

/// What the sign-in routes read from one request.
pub struct SignInRequest<'a> {
    /// The request headers, as the front door passes them on.
    pub headers: &'a HeaderMap,
    /// The API key the front door resolved and stamped for this request, if any.
    pub stamp: Option<&'a KeyIdentity>,
    /// The socket peer gdaemon observed, if one was recorded.
    pub peer: Option<IpAddr>,
    /// The listener's address, which stands in for an unusable `Host`.
    pub local: Option<SocketAddr>,
    /// Whether the request arrived over TLS.
    pub https: bool,
}

/// The browser sign-in routes over the hub's machines and capabilities and this process's
/// pending links.
pub struct SignIn<C = SystemClock> {
    pool: Option<Arc<Pool>>,
    links: Arc<SignInLinks<C>>,
    gobby_home: PathBuf,
    machine_id: String,
}

impl<C: MonotonicClock> SignIn<C> {
    /// Sign-in over `pool`, or with no hub database when `pool` is `None`, storing links in
    /// `links`. The capability signing key and the break-glass credential are read from
    /// `gobby_home`; `machine_id` is this daemon's machine, whose owner break-glass signs in.
    pub fn new(
        pool: Option<Arc<Pool>>,
        links: Arc<SignInLinks<C>>,
        gobby_home: PathBuf,
        machine_id: String,
    ) -> Self {
        Self {
            pool,
            links,
            gobby_home,
            machine_id,
        }
    }

    /// Answer one `POST /api/auth/sign-in-link`.
    pub async fn mint(&self, _request: SignInRequest<'_>) -> Response<Body> {
        let _ = (
            &self.pool,
            &self.links.clock,
            &self.gobby_home,
            &self.machine_id,
        );
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }
}
