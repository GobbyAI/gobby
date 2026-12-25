//! The production capability liveness check behind class B browser sessions.
//!
//! A port of `_managed_capability_is_live` (`src/gobby/servers/auth_service.py:674-721`): a
//! session-kind capability lives while its session row has a live status, a run-owned one while
//! its agent run is queued, pending or running, and an execution-owned one while the hub says
//! its managed execution's principal can log in. It is read again on every request. Any failure,
//! a malformed id or an unreachable hub included, reads as not live.
//!
//! The reads are the agent bearer's own. They have no time bound: Python's hub bounds a
//! statement only under an active operation deadline
//! (`src/gobby/storage/hub/postgres_pool.py:405-425`), and this check opens none.

use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use crate::front_door::admission::agent::{
    ACTIVE_AGENT_RUN_STATUSES, AgentAuthority, AuthorityUnavailable, LIVE_SESSION_STATUSES,
    login_capable, status_in,
};
use crate::front_door::admission::browser::CapabilityLiveness;
use gobby_core::session_ref;

/// Capability liveness read from the hub through its pool.
pub struct HubCapabilityLiveness {
    pool: Arc<Pool>,
}

impl HubCapabilityLiveness {
    /// Liveness read through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// `_managed_capability_is_live` before its failures are read as not live. The session
    /// kind wins over an owner, and a run over an execution.
    async fn read(&self, claims: &AgentClaims) -> anyhow::Result<bool> {
        if claims.kind == SESSION_TOKEN_KIND {
            let client = self.pool.get().await?;
            return status_in(
                &client,
                "SELECT status FROM sessions WHERE id = $1::text::uuid",
                &claims.session_id,
                &LIVE_SESSION_STATUSES,
            )
            .await;
        }
        if let Some(run_id) = claims.agent_run_id.as_deref() {
            let client = self.pool.get().await?;
            return status_in(
                &client,
                "SELECT status FROM agent_runs WHERE id = $1::text::uuid",
                run_id,
                &ACTIVE_AGENT_RUN_STATUSES,
            )
            .await;
        }
        let Some(execution_id) = claims.managed_execution_id.as_deref() else {
            return Ok(false);
        };
        let client = self.pool.get().await?;
        login_capable(&client, execution_id).await
    }
}

impl CapabilityLiveness for HubCapabilityLiveness {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            self.read(claims).await.map_err(|error| {
                tracing::warn!(error = %error, "capability liveness read failed");
                AuthorityUnavailable
            })
        })
    }
}

/// The authority behind `AuthService.verified_agent_claims`
/// (`src/gobby/servers/auth_service.py:602-610`), where a hub that cannot be reached leaves a
/// capability not live and a session reference unresolved, and is never an answer of its own.
impl AgentAuthority for HubCapabilityLiveness {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(CapabilityLiveness::is_live(self, claims).await) })
    }

    /// `_resolve_agent_session_ref` (`src/gobby/servers/auth_service.py:723-729`).
    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            let resolved: anyhow::Result<Option<String>> = async {
                let client = self.pool.get().await?;
                Ok(session_ref::resolve(&client, reference, Some(project_id)).await?)
            }
            .await;
            Ok(resolved.unwrap_or_else(|error| {
                tracing::warn!(error = %error, "session reference lookup failed; unresolved");
                None
            }))
        })
    }
}
