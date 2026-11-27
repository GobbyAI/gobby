//! The gateway surface: whether the front door mounts the native `/mcp` claim rows.
//!
//! The compiled default, [`GatewayMount::Proxy`], registers nothing, so every `/mcp` and
//! cancel request takes the unchanged fallback. [`GatewayMount::Native`] registers the exact
//! `/mcp` row and the `POST /api/mcp/tools/cancel` row, both after the refusal gate and
//! authentication.

use gobby_core::route_family::RouteFamily;

use crate::front_door::FrontDoorState;

/// Which `/mcp` mount a front door is built with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GatewayMount {
    /// The compiled default: no gateway claim row is registered.
    #[default]
    Proxy,
    /// The native gateway's claim rows are registered.
    Native,
}

impl GatewayMount {
    /// The route families a routing table is built from under this mount: `base`, with the
    /// gateway surface appended when the mount registers one.
    ///
    /// Signature only: no mount registers a surface yet.
    pub fn families(
        self,
        base: &[&'static dyn RouteFamily<FrontDoorState>],
    ) -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
        base.to_vec()
    }
}
