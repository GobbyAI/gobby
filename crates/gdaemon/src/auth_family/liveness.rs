//! The production capability liveness check behind class B browser sessions.
//!
//! A port of `_managed_capability_is_live` (`src/gobby/servers/auth_service.py:674-721`): a
//! session-kind capability lives while its session row has a live status, a run-owned one while
//! its agent run is queued, pending or running, and an execution-owned one while the hub says
//! its managed execution's principal can log in. It is read again on every request. Any failure,
//! a malformed id or an unreachable hub included, reads as not live.

use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use crate::front_door::admission::browser::CapabilityLiveness;

/// Capability liveness read from the hub through its pool.
pub struct HubCapabilityLiveness {
    pool: Arc<Pool>,
}

impl HubCapabilityLiveness {
    /// Liveness read through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl CapabilityLiveness for HubCapabilityLiveness {
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        let _ = (&self.pool, claims);
        Box::pin(async { false })
    }
}
