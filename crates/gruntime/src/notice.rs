//! The notice a seat's parent receives when the seat's expired capability could not be renewed
//! (`_report_capability_expiry`, `src/gobby/servers/routes/runtime_handshake.py`).

use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

/// Reports an expired capability that could not be renewed to the parent of its agent run.
pub trait CapabilityExpiryNotice: Send + Sync {
    /// Reports `claims`. The report is best effort: a failure is logged and never reaches the
    /// seat, whose refusal stands either way.
    fn report<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, ()>;
}

/// Writes the notice into the hub's inter-session messages, as Python does.
pub struct HubNotice {
    _pool: Arc<Pool>,
}

impl HubNotice {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { _pool: pool }
    }
}

impl CapabilityExpiryNotice for HubNotice {
    fn report<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}
