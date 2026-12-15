//! The agent caller class: a `gobby-agent-v1` bearer admitted the way Python's
//! `_classify_agent_token` admits it.
//!
//! The token is verified first, with the signing key read again for every request, so an
//! expired or forged token is refused before the route is looked at. Then come the
//! capability matrix (`route_not_permitted`), the backing capability's liveness
//! (`run_inactive`), and the identity headers (`identity_mismatch`). Liveness is read on
//! every request with no cached authority: the session row for a session token, the agent
//! run for a run-owned token, and the managed execution's principal otherwise. A liveness
//! query that fails reads as not live, as Python reads it; a hub that cannot be reached at
//! all is a 503, never an admission.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode};
use deadpool_postgres::tokio_postgres::Client;
use gobby_core::admission::{Admission, AgentClaims, Caller, Refusal};
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::capability_token::{
    SESSION_TOKEN_KIND, TokenClaims, TokenRefusal, classify_agent_token, verify_expired_agent_token,
};
use gobby_core::postgres_pool::{Pool, quote_identifier};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::auth_schema_for;
use gobby_core::session_ref;

use super::cookie::{latin1, lookup_unavailable};
use super::matrix::capability_allows;

/// The caller's project header, which wins over the target project when it is non-empty.
pub(crate) const CALLER_PROJECT_HEADER: &str = "x-gobby-caller-project-id";
/// The target project header.
pub(crate) const TARGET_PROJECT_HEADER: &str = "x-gobby-project-id";
/// The session header: the session id, or any reference that resolves to it.
pub(crate) const SESSION_HEADER: &str = "x-gobby-session-id";
/// The agent run owner header.
pub(crate) const AGENT_RUN_HEADER: &str = "x-gobby-agent-run-id";
/// The managed execution owner header.
pub(crate) const MANAGED_EXECUTION_HEADER: &str = "x-gobby-managed-execution-id";

/// Python's `LIVE_SESSION_STATUSES`.
pub(crate) const LIVE_SESSION_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

/// Python's `ACTIVE_AGENT_RUN_STATUSES`.
pub(crate) const ACTIVE_AGENT_RUN_STATUSES: [&str; 3] = ["queued", "pending", "running"];

/// The deadline on each typed lookup's hub read, as the front door's API key resolver uses.
/// A read that passes it reads as a failing query.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// No hub connection could be made, so the authority could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorityUnavailable;

/// Why a hub lookup gave no answer: no connection could be had, or the query failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// No hub connection could be made.
    Pool,
    /// The query failed or passed its deadline.
    Query,
}

/// The hub state an agent token's admission reads on every request.
pub trait AgentAuthority: Send + Sync {
    /// Whether the session, agent run or managed execution behind `claims` is live, with a
    /// failed query kept apart from a hub that cannot be reached. Only the runtime-grant
    /// adapter reads the difference. The default reads [`AgentAuthority::is_live`], whose
    /// failed query is already `Ok(false)`.
    fn liveness<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async move {
            self.is_live(claims)
                .await
                .map_err(|AuthorityUnavailable| LookupError::Pool)
        })
    }

    /// [`AgentAuthority::resolve_session`] with a failed query kept apart from an unresolved
    /// reference. Only the runtime-grant adapter reads the difference. The default reads
    /// `resolve_session`, whose failed query is already `Ok(None)`.
    fn resolve_session_checked<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, LookupError>> {
        Box::pin(async move {
            self.resolve_session(reference, project_id)
                .await
                .map_err(|AuthorityUnavailable| LookupError::Pool)
        })
    }

    /// Whether the session, agent run or managed execution behind `claims` is live. A query
    /// that fails reads as `Ok(false)`; `Err` means no query could be made.
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>>;

    /// The session id a caller's session reference (`#N`, a UUID, a prefix or an external
    /// id) names in `project_id`, or `Ok(None)` when it names none or cannot be resolved.
    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>>;
}

/// The parts of a request an agent token's admission reads.
pub struct AgentRequest<'a> {
    /// The request method.
    pub method: &'a Method,
    /// The decoded request path.
    pub path: &'a str,
    /// The request headers, for the identity headers.
    pub headers: &'a HeaderMap,
}

/// The admission for the bearer `token` on `request` at `now` (Unix seconds), with the
/// signing key read from `gobby_home` and liveness and session references read through
/// `authority`.
pub async fn classify(
    token: &str,
    gobby_home: &Path,
    now: i64,
    authority: &dyn AgentAuthority,
    request: &AgentRequest<'_>,
) -> Admission {
    classify_for_route(token, gobby_home, now, authority, request, false).await
}

pub(super) async fn classify_for_route(
    token: &str,
    gobby_home: &Path,
    now: i64,
    authority: &dyn AgentAuthority,
    request: &AgentRequest<'_>,
    native_config_patch: bool,
) -> Admission {
    let key = read_capability_signing_key(gobby_home).ok();
    let verified = match classify_agent_token(token, key.as_ref(), now) {
        Ok(verified) => verified,
        Err(refusal) => {
            if matches!(refusal, TokenRefusal::CapabilityExpired)
                && let Some(expired) = verify_expired_agent_token(token, key.as_ref(), now)
                && let Some(claims) = renewal(expired, authority, request).await
            {
                return Admission::Admitted(Caller::AgentRenewal(claims));
            }
            return refused(refusal.code());
        }
    };
    let bind_identity = if native_config_patch {
        true
    } else {
        let Some(entry) = capability_allows(request.method, request.path) else {
            return refused("route_not_permitted");
        };
        entry.bind_identity
    };
    let claims = agent_claims(verified);
    match authority.is_live(&claims).await {
        Err(AuthorityUnavailable) => return lookup_unavailable(),
        Ok(false) => return refused("run_inactive"),
        Ok(true) => {}
    }
    match identity_matches(authority, &claims, request.headers, bind_identity).await {
        Err(AuthorityUnavailable) => lookup_unavailable(),
        Ok(false) => refused("identity_mismatch"),
        Ok(true) => Admission::Admitted(Caller::Agent(claims)),
    }
}

/// The handshake, the one route an expired token may still reach.
const HANDSHAKE_PATH: &str = "/api/runtime/handshake";

/// The claims of an expired token that may renew its own grant (`expired_renewal_claims`,
/// auth_service.py): on the handshake alone, for a live agent run, from the seat the claims
/// name. A lookup that fails reads as not live or not matching, a hub outage included, so every
/// other request keeps the refusal of an expired token.
async fn renewal(
    expired: TokenClaims,
    authority: &dyn AgentAuthority,
    request: &AgentRequest<'_>,
) -> Option<AgentClaims> {
    if *request.method != Method::POST || request.path != HANDSHAKE_PATH {
        return None;
    }
    let claims = agent_claims(expired);
    claims.agent_run_id.as_ref()?;
    let live = authority.liveness(&claims).await == Ok(true);
    (live && identity_matches_checked(authority, &claims, request.headers, true).await == Ok(true))
        .then_some(claims)
}

/// The admitted claims of a verified token. A token with no kind carries the empty kind:
/// the verifier refuses an empty one, so it can only mean absent, and it never reads as a
/// session token.
pub(crate) fn agent_claims(verified: TokenClaims) -> AgentClaims {
    AgentClaims {
        kind: verified.kind.unwrap_or_default(),
        session_id: verified.session_id,
        project_id: verified.project_id,
        machine_id: verified.machine_id,
        agent_run_id: verified.agent_run_id,
        managed_execution_id: verified.managed_execution_id,
        iat: verified.iat,
        exp: verified.exp,
    }
}

fn refused(code: &'static str) -> Admission {
    Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some(code)))
}

/// Python's `a or b`: `a` unless it is absent or empty, else `b` as it is.
fn or_else<'a>(first: Option<&'a str>, second: Option<&'a str>) -> Option<&'a str> {
    first.filter(|value| !value.is_empty()).or(second)
}

/// How a session reference is resolved: through `resolve_session`, or through
/// `resolve_session_checked`.
type Resolve<E> =
    for<'a> fn(&'a dyn AgentAuthority, &'a str, &'a str) -> BoxFut<'a, Result<Option<String>, E>>;

/// Python's `_agent_identity_matches`: the identity headers against the claims. A header
/// that is present but empty is still present for the presence checks.
async fn identity_matches(
    authority: &dyn AgentAuthority,
    claims: &AgentClaims,
    headers: &HeaderMap,
    bind_identity: bool,
) -> Result<bool, AuthorityUnavailable> {
    let resolve: Resolve<AuthorityUnavailable> =
        |authority, reference, project| authority.resolve_session(reference, project);
    identity_matches_by(authority, resolve, claims, headers, bind_identity).await
}

/// [`identity_matches`] with a failed session-reference query kept apart from an unresolved
/// reference, for the runtime-grant adapter.
pub(super) async fn identity_matches_checked(
    authority: &dyn AgentAuthority,
    claims: &AgentClaims,
    headers: &HeaderMap,
    bind_identity: bool,
) -> Result<bool, LookupError> {
    let resolve: Resolve<LookupError> =
        |authority, reference, project| authority.resolve_session_checked(reference, project);
    identity_matches_by(authority, resolve, claims, headers, bind_identity).await
}

async fn identity_matches_by<E>(
    authority: &dyn AgentAuthority,
    resolve: Resolve<E>,
    claims: &AgentClaims,
    headers: &HeaderMap,
    bind_identity: bool,
) -> Result<bool, E> {
    let header = |name: &str| headers.get(name).map(latin1);
    let caller_project_header = header(CALLER_PROJECT_HEADER);
    let target_project_header = header(TARGET_PROJECT_HEADER);
    let caller_project = or_else(
        caller_project_header.as_deref(),
        target_project_header.as_deref(),
    );
    let session_ref = header(SESSION_HEADER);
    let run_id = header(AGENT_RUN_HEADER);
    let managed_execution_id = header(MANAGED_EXECUTION_HEADER);
    if bind_identity && (caller_project.is_none() || session_ref.is_none()) {
        return Ok(false);
    }
    if caller_project.is_some_and(|project| project != claims.project_id) {
        return Ok(false);
    }
    if let Some(reference) = session_ref.as_deref()
        && reference != claims.session_id
    {
        // A `#N`, a prefix or an external id is a legal spelling of the claimed session, so
        // the resolved id is compared, never the raw reference.
        let resolved = resolve(authority, reference, &claims.project_id).await?;
        if resolved.as_deref() != Some(claims.session_id.as_str()) {
            return Ok(false);
        }
    }
    let expected_owner = or_else(
        claims.agent_run_id.as_deref(),
        claims.managed_execution_id.as_deref(),
    );
    let supplied_owner = or_else(run_id.as_deref(), managed_execution_id.as_deref());
    if run_id.is_some() && claims.agent_run_id.is_none() {
        return Ok(false);
    }
    if managed_execution_id.is_some() && claims.managed_execution_id.is_none() {
        return Ok(false);
    }
    if claims.kind == SESSION_TOKEN_KIND {
        // A session token has no owner, and an owner header was refused above.
        return Ok(true);
    }
    Ok(match supplied_owner {
        Some(supplied) => Some(supplied) == expected_owner,
        None => !bind_identity,
    })
}

/// The agent authority read from the hub through its pool. Request authentication reads have
/// no time bound: Python's hub bounds a statement only under an active operation deadline
/// (`src/gobby/storage/hub/postgres_pool.py:405-425`), and request authentication opens none.
/// The typed lookups (`liveness`, `resolve_session_checked`) keep the statement deadline, so
/// a stalled read surfaces as their lookup outage (gobby#23088, 1416a15b).
pub struct HubAgentAuthority {
    pool: Arc<Pool>,
}

impl HubAgentAuthority {
    /// An authority reading through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// A pooled connection, or `AuthorityUnavailable` when none can be had.
    async fn client(&self) -> Result<deadpool_postgres::Client, AuthorityUnavailable> {
        self.pool.get().await.map_err(|error| {
            tracing::warn!(error = %error, "agent authority pool unavailable");
            AuthorityUnavailable
        })
    }

    /// The liveness of `claims`, a failed query reading as `Err(Query)`. With `bound`, the
    /// read runs under the statement deadline and a passed deadline is a failed query.
    async fn checked_liveness(
        &self,
        claims: &AgentClaims,
        bound: bool,
    ) -> Result<bool, LookupError> {
        if claims.kind != SESSION_TOKEN_KIND
            && claims.agent_run_id.is_none()
            && claims.managed_execution_id.is_none()
        {
            return Ok(false);
        }
        let client = self
            .client()
            .await
            .map_err(|AuthorityUnavailable| LookupError::Pool)?;
        let read = live_in(&client, claims);
        let live = if bound {
            bounded(read).await
        } else {
            read.await
        };
        live.map_err(|error| {
            tracing::warn!(error = %error, "agent liveness query failed");
            LookupError::Query
        })
    }
}

/// Whether the capability behind `claims` is live: the session row for a session token, the
/// agent run for a run-owned token, and the managed execution's principal otherwise.
async fn live_in(client: &Client, claims: &AgentClaims) -> anyhow::Result<bool> {
    if claims.kind == SESSION_TOKEN_KIND {
        status_in(
            client,
            "SELECT status FROM sessions WHERE id = $1::text::uuid",
            &claims.session_id,
            &LIVE_SESSION_STATUSES,
        )
        .await
    } else if let Some(run_id) = claims.agent_run_id.as_deref() {
        status_in(
            client,
            "SELECT status FROM agent_runs WHERE id = $1::text::uuid",
            run_id,
            &ACTIVE_AGENT_RUN_STATUSES,
        )
        .await
    } else {
        let execution_id = claims.managed_execution_id.as_deref().unwrap_or_default();
        login_capable(client, execution_id).await
    }
}

impl AgentAuthority for HubAgentAuthority {
    /// A failed query reads as not live, as Python reads it; a hub that cannot be reached is
    /// `AuthorityUnavailable`.
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            match self.checked_liveness(claims, false).await {
                Ok(live) => Ok(live),
                Err(LookupError::Query) => Ok(false),
                Err(LookupError::Pool) => Err(AuthorityUnavailable),
            }
        })
    }

    fn liveness<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(self.checked_liveness(claims, true))
    }

    fn resolve_session_checked<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, LookupError>> {
        Box::pin(async move {
            let client = self
                .client()
                .await
                .map_err(|AuthorityUnavailable| LookupError::Pool)?;
            bounded(async {
                session_ref::resolve(&client, reference, Some(project_id))
                    .await
                    .map_err(anyhow::Error::from)
            })
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "session reference lookup failed");
                LookupError::Query
            })
        })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            let client = self.client().await?;
            let resolved = session_ref::resolve(&client, reference, Some(project_id)).await;
            Ok(resolved.unwrap_or_else(|error| {
                tracing::warn!(error = %error, "session reference lookup failed; unresolved");
                None
            }))
        })
    }
}

/// Class B liveness is the agent bearer's: Python's `_managed_capability_is_live` decides
/// both (auth_service.py:302, 676). A hub that cannot be reached reads as not live, so the
/// cookie is refused and never admitted.
impl super::browser::CapabilityLiveness for HubAgentAuthority {
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async move { AgentAuthority::is_live(self, claims).await.unwrap_or(false) })
    }
}

/// `read` under the statement deadline, a passed deadline reading as an error.
async fn bounded<T>(read: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::time::timeout(STATEMENT_TIMEOUT, read).await?
}

/// Whether the one-row `status` that `sql` reads for `id` is one of `statuses`. A missing
/// row or a NULL status is not.
pub(crate) async fn status_in(
    client: &Client,
    sql: &str,
    id: &str,
    statuses: &[&str],
) -> anyhow::Result<bool> {
    let row = client.query_opt(sql, &[&id]).await?;
    let status: Option<String> = match row {
        Some(row) => row.try_get(0)?,
        None => None,
    };
    Ok(status.is_some_and(|status| statuses.contains(&status.as_str())))
}

/// Whether the managed execution's principal can log in, through the hub's own
/// `managed_execution_is_login_capable` in the auth schema that serves this hub.
pub(crate) async fn login_capable(client: &Client, execution_id: &str) -> anyhow::Result<bool> {
    let schema: String = client
        .query_one("SELECT current_schema()::text", &[])
        .await?
        .try_get(0)?;
    let auth_schema = quote_identifier(&auth_schema_for(&schema))?;
    let row = client
        .query_one(
            &format!("SELECT {auth_schema}.managed_execution_is_login_capable($1::text::uuid)"),
            &[&execution_id],
        )
        .await?;
    let capable: Option<bool> = row.try_get(0)?;
    Ok(capable == Some(true))
}
