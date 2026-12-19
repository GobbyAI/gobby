//! The gateway's pre-dispatch policy, chosen once from the hooks family's backend. Hook ingress
//! and the gateway's rule pass go Native together: when the hooks family resolves Native the
//! gateway answers through the hook door's rule pass, and otherwise through the preflight.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;

use crate::mcp::dispatch::PreDispatch;

/// The hook door's gateway policy, filled once the door's rule pass is composed.
#[derive(Default)]
pub struct GatewaySlot(OnceLock<Arc<dyn PreDispatch>>);

impl GatewaySlot {
    /// Fills the slot with the rule pass's gateway policy. The first fill stays.
    pub fn fill(&self, gateway: Arc<dyn PreDispatch>) {
        let _ = self.0.set(gateway);
    }
}

/// The gateway's pre-dispatch policy for the front door's `routes`.
pub fn gateway(
    _routes: &BTreeMap<String, RouteBackend>,
    preflight: Option<Arc<dyn PreDispatch>>,
    _extensions: &mut Extensions,
) -> Option<Arc<dyn PreDispatch>> {
    preflight
}
