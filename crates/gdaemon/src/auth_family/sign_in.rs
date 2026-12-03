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
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, ORIGIN, REFERRER_POLICY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::postgres_pool::Pool;
use rand::RngCore;
use rand::rngs::OsRng;

use super::keys::{canonical_uuid, json_response, machine_owner, no_database};
use super::limiter::{MonotonicClock, SystemClock};
use super::liveness::HubCapabilityLiveness;
use super::status::global_handler_answer;
use crate::front_door::admission::agent::{
    self, AGENT_RUN_HEADER, AgentRequest, CALLER_PROJECT_HEADER, MANAGED_EXECUTION_HEADER,
    SESSION_HEADER, TARGET_PROJECT_HEADER,
};
use crate::front_door::admission::browser::{
    BrowserTestingRegistry, hostname, is_loopback_host, netloc,
};
use crate::front_door::admission::cookie::{bearer_token, latin1, token_hash};
use crate::front_door::admission::local::{BreakGlassRequest, break_glass_admits};
use crate::front_door::admission::unix_now;
use crate::front_door::auth::KeyIdentity;
use crate::front_door::browser_testing::first_host;

/// How long a link lives (`_LINK_TTL`, `src/gobby/servers/routes/browser_sign_in.py:34`).
const LINK_TTL: Duration = Duration::from_secs(120);
/// The live links that refuse another (`src/gobby/servers/routes/browser_sign_in.py:156`).
const MAX_PENDING_LINKS: usize = 1024;

const MINT_PATH: &str = "/api/auth/sign-in-link";

/// The headers a managed link keeps (`src/gobby/servers/routes/browser_sign_in.py:143-150`).
const MANAGED_HEADERS: [&str; 6] = [
    "authorization",
    SESSION_HEADER,
    TARGET_PROJECT_HEADER,
    CALLER_PROJECT_HEADER,
    AGENT_RUN_HEADER,
    MANAGED_EXECUTION_HEADER,
];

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

    /// Drop the expired links, then store one expiring [`LINK_TTL`] from now under `token_hash`
    /// unless [`MAX_PENDING_LINKS`] are live, and say whether it was stored
    /// (`src/gobby/servers/routes/browser_sign_in.py:152-160`).
    fn store(
        &self,
        token_hash: String,
        principal: Principal,
        origin: String,
        managed_headers: Option<HeaderMap>,
    ) -> bool {
        let now = self.clock.now();
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|_, link| link.deadline > now);
        if pending.len() >= MAX_PENDING_LINKS {
            return false;
        }
        pending.insert(
            token_hash,
            PendingLink {
                principal,
                origin,
                deadline: now + LINK_TTL,
                managed_headers,
            },
        );
        true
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

    /// Answer one `POST /api/auth/sign-in-link`: the one-use link and its 120 seconds, stored
    /// before it is answered (`src/gobby/servers/routes/browser_sign_in.py:121-165`).
    pub async fn mint(&self, request: SignInRequest<'_>) -> Response<Body> {
        let Some(origin) = origin(&request) else {
            return refused(StatusCode::FORBIDDEN, "Loopback origin required");
        };
        let principal = match self.principal(&request).await {
            Ok(Some(principal)) => principal,
            Ok(None) => {
                return refused(
                    StatusCode::UNAUTHORIZED,
                    "Verified operator or managed credential required",
                );
            }
            Err(Unresolved::NoDatabase) => return no_database(),
            Err(Unresolved::Failed(error)) => {
                return global_handler_answer("POST", MINT_PATH, &error);
            }
        };
        // `secrets.token_urlsafe(32)`.
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token = URL_SAFE_NO_PAD.encode(raw);
        let managed_headers = (principal.source == PrincipalSource::Managed)
            .then(|| managed_headers(request.headers));
        if !self.links.store(
            token_hash(&token),
            principal.clone(),
            origin.clone(),
            managed_headers,
        ) {
            return refused(StatusCode::TOO_MANY_REQUESTS, "Too many pending links");
        }
        audit("browser_sign_in_minted", &principal);
        // Neither part needs escaping: the origin's host is one of three names, its port is
        // digits, and the token is base64url.
        no_store(
            StatusCode::OK,
            format!(
                r#"{{"url":"{origin}/api/auth/sign-in?token={token}","expires_in":{}}}"#,
                LINK_TTL.as_secs()
            ),
        )
    }

    /// Answer one `GET /api/auth/sign-in` whose raw query string is `query`. A managed caller's
    /// session is minted in `registry`.
    pub async fn consume(
        &self,
        _request: SignInRequest<'_>,
        _query: Option<&str>,
        _registry: &BrowserTestingRegistry,
    ) -> Response<Body> {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }

    /// `_principal` (`src/gobby/servers/routes/browser_sign_in.py:74-99`). A refused capability,
    /// or one whose machine has no row, leaves the decision to break-glass; a machine lookup
    /// that fails does not.
    async fn principal(
        &self,
        request: &SignInRequest<'_>,
    ) -> Result<Option<Principal>, Unresolved> {
        if let Some(stamp) = request.stamp {
            return Ok(Some(Principal {
                user_id: stamp.user_id.clone(),
                source: PrincipalSource::Operator,
                session_id: None,
                run_id: None,
                key_id: Some(stamp.key_id.clone()),
            }));
        }
        if let Some(claims) = self.verified_agent_claims(request.headers).await
            && let Some(user_id) = self.machine_owner(&claims.machine_id).await?
        {
            return Ok(Some(Principal {
                user_id,
                source: PrincipalSource::Managed,
                session_id: Some(claims.session_id),
                // `claims.agent_run_id or claims.managed_execution_id`.
                run_id: claims
                    .agent_run_id
                    .filter(|run_id| !run_id.is_empty())
                    .or(claims.managed_execution_id),
                key_id: None,
            }));
        }
        let break_glass = BreakGlassRequest {
            peer: request.peer,
            websocket: false,
            headers: request.headers,
        };
        if !break_glass_admits(&self.gobby_home, &break_glass) {
            return Ok(None);
        }
        let owner = self.machine_owner(&self.machine_id).await?;
        Ok(owner.map(|user_id| Principal {
            user_id,
            source: PrincipalSource::OperatorLocal,
            session_id: None,
            run_id: None,
            key_id: None,
        }))
    }

    /// `AuthService.verified_agent_claims` (`src/gobby/servers/auth_service.py:602-610`) in the
    /// mint route's context. With no hub database nothing is live, so there are no claims.
    async fn verified_agent_claims(&self, headers: &HeaderMap) -> Option<AgentClaims> {
        let token = bearer_token(headers)??;
        let authority = HubCapabilityLiveness::new(Arc::clone(self.pool.as_ref()?));
        let request = AgentRequest {
            method: &Method::POST,
            path: MINT_PATH,
            headers,
        };
        match agent::classify(&token, &self.gobby_home, unix_now(), &authority, &request).await {
            Admission::Admitted(Caller::Agent(claims)) => Some(claims),
            _ => None,
        }
    }

    /// The owner of `machine_id`, or `None` for a machine with no row.
    async fn machine_owner(&self, machine_id: &str) -> Result<Option<String>, Unresolved> {
        let pool = self.pool.as_ref().ok_or(Unresolved::NoDatabase)?;
        let machine = canonical_uuid(machine_id)?;
        let client = pool.get().await.map_err(anyhow::Error::from)?;
        Ok(machine_owner(&client, &machine).await?)
    }
}

/// Why a principal could not be decided.
enum Unresolved {
    /// `require_hub_database` found no hub database.
    NoDatabase,
    /// The machine lookup failed: the global handler answers.
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Unresolved {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// `_origin` (`src/gobby/servers/routes/browser_sign_in.py:57-71`): the request's own
/// `scheme://netloc` when its host, its peer and any forwarded client are loopback and a supplied
/// `Origin` is exactly that, else `None`.
fn origin(request: &SignInRequest<'_>) -> Option<String> {
    let host = first_host(request.headers);
    let hostname = hostname(host, request.local)?;
    if !matches!(hostname.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    // Python's `is_loopback_host` on the peer: an IPv4-mapped loopback address counts.
    if !request.peer?.to_canonical().is_loopback() {
        return None;
    }
    let (scheme, default_port) = if request.https {
        ("https", 443)
    } else {
        ("http", 80)
    };
    let netloc = netloc(host, request.local, default_port)?;
    let origin = format!("{scheme}://{netloc}");
    if let Some(supplied) = request.headers.get(ORIGIN)
        && supplied.as_bytes() != origin.as_bytes()
    {
        return None;
    }
    // A relayed external peer is never an operator-local request.
    if let Some(forwarded) = request.headers.get("x-forwarded-for")
        && !is_loopback_host(&latin1(forwarded))
    {
        return None;
    }
    Some(origin)
}

/// The headers that verified a managed caller. Python builds them as a dict over every header,
/// so the last of a repeated one is kept (`src/gobby/servers/routes/browser_sign_in.py:137-151`).
fn managed_headers(headers: &HeaderMap) -> HeaderMap {
    MANAGED_HEADERS
        .into_iter()
        .filter_map(|name| {
            let value = headers.get_all(name).iter().next_back()?.clone();
            Some((HeaderName::from_static(name), value))
        })
        .collect()
}

/// `_audit` (`src/gobby/servers/routes/browser_sign_in.py:102-113`) for an event with no auth
/// session: verified provenance only, never a bearer, a token or a hash.
fn audit(event: &str, principal: &Principal) {
    let source = match principal.source {
        PrincipalSource::Operator => "operator",
        PrincipalSource::Managed => "managed",
        PrincipalSource::OperatorLocal => "operator-local",
    };
    tracing::info!(
        "{event} user_id={} source={source} session_id={} run_id={} key_id={} \
         auth_session_id=None",
        principal.user_id,
        principal.session_id.as_deref().unwrap_or("None"),
        principal.run_id.as_deref().unwrap_or("None"),
        principal.key_id.as_deref().unwrap_or("None"),
    );
}

/// A refusal the route builds itself.
fn refused(status: StatusCode, error: &'static str) -> Response<Body> {
    no_store(status, format!(r#"{{"error":"{error}"}}"#))
}

/// A JSON answer with `_NO_STORE`'s headers (`src/gobby/servers/routes/browser_sign_in.py:36`).
fn no_store(status: StatusCode, body: String) -> Response<Body> {
    let mut response = json_response(status, body);
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}
