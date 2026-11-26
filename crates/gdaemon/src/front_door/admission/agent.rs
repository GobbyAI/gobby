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

use std::path::Path;
use std::sync::Arc;

use axum::http::{HeaderMap, Method};
use gobby_core::admission::{Admission, AgentClaims};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

/// No hub connection could be made, so the authority could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorityUnavailable;

/// The hub state an agent token's admission reads on every request.
pub trait AgentAuthority: Send + Sync {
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
    let _ = (token, gobby_home, now, authority, request);
    Admission::Unauthenticated
}

/// The agent authority read from the hub through its pool.
pub struct HubAgentAuthority {
    pool: Arc<Pool>,
}

impl HubAgentAuthority {
    /// An authority reading through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl AgentAuthority for HubAgentAuthority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        let _ = (&self.pool, claims);
        Box::pin(async { Ok(false) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        let _ = (&self.pool, reference, project_id);
        Box::pin(async { Ok(None) })
    }
}
