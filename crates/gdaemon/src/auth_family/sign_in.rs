//! Short-lived, one-use loopback browser sign-in links: `POST /api/auth/sign-in-link` mints one
//! for a verified operator or managed caller, and `GET /api/auth/sign-in` exchanges it for a
//! session cookie.
//!
//! A port of `mint` and `consume` (`src/gobby/servers/routes/browser_sign_in.py:121-245`). Either
//! request must come from a loopback peer to a loopback origin. Mint resolves the principal from
//! the stamped key, a managed bearer or break-glass, in that order, and cookies are never read.
//! Pending links are keyed by the token's hash and live in this process alone: a restart drops
//! them. Their lock covers map operations alone, and a link is removed before any database work.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, LOCATION, ORIGIN, REFERRER_POLICY, SET_COOKIE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::{Admission, AgentClaims, Caller, query_pairs};
use gobby_core::bootstrap::is_loopback_host;
use gobby_core::postgres_pool::Pool;
use rand::RngCore;
use rand::rngs::OsRng;

use super::keys::{canonical_uuid, json_response, machine_owner, no_database};
use super::limiter::{MonotonicClock, SystemClock};
use super::liveness::HubCapabilityLiveness;
use super::sessions::AuthSessions;
use super::status::global_handler_answer;
use crate::front_door::admission::agent::{
    self, AGENT_RUN_HEADER, AgentRequest, CALLER_PROJECT_HEADER, MANAGED_EXECUTION_HEADER,
    SESSION_HEADER, TARGET_PROJECT_HEADER,
};
use crate::front_door::admission::browser::{BrowserTestingRegistry, hostname, netloc};
use crate::front_door::admission::cookie::{SESSION_COOKIE, bearer_token, latin1, token_hash};
use crate::front_door::admission::local::{BreakGlassRequest, break_glass_admits};
use crate::front_door::admission::unix_now;
use crate::front_door::auth::KeyIdentity;
use crate::front_door::browser_testing::first_host;

/// How long a link lives (`_LINK_TTL`, `src/gobby/servers/routes/browser_sign_in.py:34`).
const LINK_TTL: Duration = Duration::from_secs(120);
/// The live links that refuse another (`src/gobby/servers/routes/browser_sign_in.py:156`).
const MAX_PENDING_LINKS: usize = 1024;

/// How long an opened link's session lasts (`_SESSION_SECONDS`,
/// `src/gobby/servers/routes/browser_sign_in.py:35`).
const SESSION_TTL: Duration = Duration::from_secs(3600);

pub(super) const MINT_PATH: &str = "/api/auth/sign-in-link";
pub(super) const CONSUME_PATH: &str = "/api/auth/sign-in";

const ORIGIN_REQUIRED: &str = "Loopback origin required";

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

    /// Remove and answer the live link stored under `token_hash` if it was minted on `origin`,
    /// else leave it (`src/gobby/servers/routes/browser_sign_in.py:182-188`). The expired links
    /// are dropped too, so that no managed caller's bearer waits in memory for the next mint.
    fn take(&self, token_hash: &str, origin: &str) -> Option<PendingLink> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now();
        pending.retain(|_, link| link.deadline > now);
        if pending.get(token_hash)?.origin != origin {
            return None;
        }
        pending.remove(token_hash)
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
            return refused(StatusCode::FORBIDDEN, ORIGIN_REQUIRED);
        };
        let principal = match self.principal(&request).await {
            Ok(Some(principal)) => principal,
            Ok(None) => {
                return refused(
                    StatusCode::UNAUTHORIZED,
                    "Verified operator or managed credential required",
                );
            }
            Err(error) => return error.answer("POST", MINT_PATH),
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
        audit("browser_sign_in_minted", &principal, None);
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

    /// Answer one `GET /api/auth/sign-in` whose raw query string is `query`: a redirect to `/`
    /// that sets the session cookie. The link is removed first, so it opens once whatever follows.
    /// A managed caller's session is minted in `registry`, and an operator's is an `auth_sessions`
    /// row (`src/gobby/servers/routes/browser_sign_in.py:167-245`).
    pub async fn consume(
        &self,
        request: SignInRequest<'_>,
        query: Option<&str>,
        registry: &BrowserTestingRegistry,
    ) -> Response<Body> {
        let Some(origin) = origin(&request) else {
            return refused(StatusCode::FORBIDDEN, ORIGIN_REQUIRED);
        };
        let Some(PendingLink {
            principal,
            managed_headers,
            ..
        }) = link_token(query).and_then(|token| self.links.take(&token_hash(&token), &origin))
        else {
            return refused(StatusCode::UNAUTHORIZED, "Invalid or expired sign-in link");
        };
        let (token, row_id) = if let Some(headers) = &managed_headers {
            // The mint request again, from its kept headers alone: they hold no stamp.
            let minting = SignInRequest {
                headers,
                stamp: None,
                ..request
            };
            match self.principal(&minting).await {
                Ok(Some(current)) if current == principal => {}
                Ok(_) => {
                    return refused(
                        StatusCode::UNAUTHORIZED,
                        "Minting run is no longer authorized",
                    );
                }
                Err(error) => return error.answer("GET", CONSUME_PATH),
            }
            // Read again, as Python does: the capability can die after the principal is decided.
            let Some(claims) = self.verified_agent_claims(headers).await else {
                return refused(StatusCode::UNAUTHORIZED, "Run expired");
            };
            (registry.mint(&principal.user_id, &claims), None)
        } else {
            match self.operator_session(&principal.user_id).await {
                Ok(session) => session,
                Err(error) => return error.answer("GET", CONSUME_PATH),
            }
        };
        match signed_in(&token, origin.starts_with("https://")) {
            Ok(response) => {
                audit("browser_sign_in_consumed", &principal, row_id.as_deref());
                response
            }
            Err(error) => global_handler_answer("GET", CONSUME_PATH, &error),
        }
    }

    /// A new session row for `user_id`: its token, and its id for the audit line
    /// (`src/gobby/servers/routes/browser_sign_in.py:223-233`).
    async fn operator_session(
        &self,
        user_id: &str,
    ) -> Result<(String, Option<String>), Unresolved> {
        let pool = self.pool.as_ref().ok_or(Unresolved::NoDatabase)?;
        let sessions = AuthSessions::new(Arc::clone(pool));
        let token = sessions.create_lasting(user_id, SESSION_TTL).await?.token;
        let row_id = sessions.row_id(&token).await?;
        Ok((token, row_id))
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
            // Python verifies an unexpired token only, and a renewal or grant is never
            // classified on this path; neither is an agent the mint can name.
            Admission::Admitted(
                Caller::AgentRenewal(_)
                | Caller::RuntimeGrant(_)
                | Caller::ApiKey { .. }
                | Caller::BreakGlass
                | Caller::Browser { .. }
                | Caller::BrowserConfined(_)
                | Caller::Internal { .. }
                | Caller::DaemonOwned { .. },
            )
            | Admission::Unauthenticated
            | Admission::Rejected(_) => None,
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

/// Why a principal could not be decided or a session row could not be created.
enum Unresolved {
    /// `require_hub_database` found no hub database.
    NoDatabase,
    /// A database operation failed: the global handler answers.
    Failed(anyhow::Error),
}

impl Unresolved {
    /// Python's answer for it on `method path`.
    fn answer(&self, method: &str, path: &str) -> Response<Body> {
        match self {
            Self::NoDatabase => no_database(),
            Self::Failed(error) => global_handler_answer(method, path, error),
        }
    }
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

/// The query's one `token`, blank ones counted, when it is 32 to 128 characters long
/// (`src/gobby/servers/routes/browser_sign_in.py:174-175`).
fn link_token(query: Option<&str>) -> Option<String> {
    let mut tokens = query_pairs(query?)
        .into_iter()
        .filter(|(name, _)| name == "token")
        .map(|(_, value)| value);
    let token = tokens.next()?;
    (tokens.next().is_none() && (32..=128).contains(&token.chars().count())).then_some(token)
}

/// The 303 to `/` that sets the session cookie, `Secure` on an https origin alone. The cookie's
/// attributes are in `Morsel`'s sorted order
/// (`src/gobby/servers/routes/browser_sign_in.py:234-243`).
fn signed_in(token: &str, secure: bool) -> anyhow::Result<Response<Body>> {
    let cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; Max-Age={}; Path=/; SameSite=strict{}",
        SESSION_TTL.as_secs(),
        if secure { "; Secure" } else { "" }
    );
    // Both kinds of token are ASCII letters, digits, `-`, `_` and `.`, always a valid value.
    let cookie = HeaderValue::from_str(&cookie)?;
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SEE_OTHER;
    let headers = response.headers_mut();
    headers.insert(LOCATION, HeaderValue::from_static("/"));
    headers.insert(SET_COOKIE, cookie);
    Ok(with_no_store(response))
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

/// `_audit` (`src/gobby/servers/routes/browser_sign_in.py:102-113`): verified provenance and the
/// session row's id, never a bearer, a token or a hash.
fn audit(event: &str, principal: &Principal, auth_session_id: Option<&str>) {
    let source = match principal.source {
        PrincipalSource::Operator => "operator",
        PrincipalSource::Managed => "managed",
        PrincipalSource::OperatorLocal => "operator-local",
    };
    tracing::info!(
        "{event} user_id={} source={source} session_id={} run_id={} key_id={} \
         auth_session_id={}",
        principal.user_id,
        principal.session_id.as_deref().unwrap_or("None"),
        principal.run_id.as_deref().unwrap_or("None"),
        principal.key_id.as_deref().unwrap_or("None"),
        auth_session_id.unwrap_or("None"),
    );
}

/// A refusal the route builds itself.
fn refused(status: StatusCode, error: &'static str) -> Response<Body> {
    no_store(status, format!(r#"{{"error":"{error}"}}"#))
}

/// A JSON answer with `_NO_STORE`'s headers.
fn no_store(status: StatusCode, body: String) -> Response<Body> {
    with_no_store(json_response(status, body))
}

/// `response` with `_NO_STORE`'s headers (`src/gobby/servers/routes/browser_sign_in.py:36`).
fn with_no_store(mut response: Response<Body>) -> Response<Body> {
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}
