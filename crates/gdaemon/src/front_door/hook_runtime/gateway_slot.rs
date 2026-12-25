//! The gateway's pre-dispatch policy, chosen once from the hooks family's backend. Hook ingress
//! and the gateway's rule pass go Native together: when the hooks family resolves Native the
//! gateway answers through the hook door's rule pass, and otherwise through the preflight.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use gobby_ingress::family::HOOKS_FAMILY;

use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::mcp::completion::native_after::NativeAfter;
use crate::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PolicyStamp, PreDispatch,
    ToolScopeEvaluation,
};
use crate::mcp::in_process::VerifiedScopeCaller;
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;

use super::pre_dispatch_failure::FailureWriter;

/// The hook door's gateway policy, filled once the door's rule pass is composed.
#[derive(Default)]
pub struct GatewaySlot {
    bound: OnceLock<BoundGateway>,
    pub(crate) failure_writer: OnceLock<Arc<FailureWriter>>,
}

struct BoundGateway {
    before: Arc<dyn PreDispatch>,
    after: Option<Arc<dyn NativeAfter>>,
}

impl GatewaySlot {
    /// Fills the slot with the rule pass's gateway policy. The first fill stays.
    pub fn fill(&self, gateway: Arc<dyn PreDispatch>) {
        let _ = self.bound.set(BoundGateway {
            before: gateway,
            after: None,
        });
    }

    pub(super) fn fill_passes(&self, before: Arc<dyn PreDispatch>, after: Arc<dyn NativeAfter>) {
        let _ = self.bound.set(BoundGateway {
            before,
            after: Some(after),
        });
    }

    pub(crate) fn native_after(&self) -> Option<Arc<dyn NativeAfter>> {
        self.bound.get()?.after.clone()
    }
}

/// The gateway's pre-dispatch policy for the front door's `routes`. Hooks Native: the hook
/// door's, through a [`GatewaySlot`] published in `extensions` for the door to fill, whatever
/// the preflight. Otherwise the preflight as given.
pub fn gateway(
    routes: &BTreeMap<String, RouteBackend>,
    preflight: Option<Arc<dyn PreDispatch>>,
    extensions: &mut Extensions,
) -> Option<Arc<dyn PreDispatch>> {
    let native = activation_plan(FAMILIES, routes)
        .iter()
        .any(|entry| entry.family.name() == HOOKS_FAMILY && entry.backend == RouteBackend::Native);
    if !native {
        return preflight;
    }
    let slot = Arc::new(GatewaySlot::default());
    extensions.insert_shared(Arc::clone(&slot));
    Some(Arc::new(LateGateway(slot)))
}

/// Answers through the slot's policy. Unfilled it refuses as unavailable and admits no effect.
struct LateGateway(Arc<GatewaySlot>);

impl LateGateway {
    fn bound(&self) -> Option<&dyn PreDispatch> {
        self.0.bound.get().map(|bound| bound.before.as_ref())
    }
}

impl PreDispatch for LateGateway {
    fn deadline(&self) -> Duration {
        self.bound()
            .map_or(PREFLIGHT_TIMEOUT, PreDispatch::deadline)
    }

    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        match self.0.bound.get() {
            Some(bound) => {
                if let Some(writer) = self.0.failure_writer.get() {
                    ctx.bind_failure_writer(Arc::clone(writer));
                }
                bound.before.before(ctx, call)
            }
            None => Box::pin(async { Err(PolicyError::Unavailable) }),
        }
    }

    fn evaluate_tool_scope<'a>(
        &'a self,
        context: &'a CallContext,
        caller: &'a VerifiedScopeCaller<'_>,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        match self.bound() {
            Some(policy) => policy.evaluate_tool_scope(context, caller, call),
            None => Box::pin(async { Err(PolicyError::Unavailable) }),
        }
    }

    fn admits_effect(&self, stamp: &PolicyStamp) -> bool {
        self.bound()
            .is_some_and(|policy| policy.admits_effect(stamp))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;

    /// A policy whose scope answer no default gives.
    struct Scoped;

    impl PreDispatch for Scoped {
        fn deadline(&self) -> Duration {
            PREFLIGHT_TIMEOUT
        }

        fn before<'a>(
            &'a self,
            _ctx: &'a CallContext,
            _call: &'a CanonicalCall,
        ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
            Box::pin(async { Ok(PolicyOutcome::Allow) })
        }

        fn evaluate_tool_scope<'a>(
            &'a self,
            _context: &'a CallContext,
            _caller: &'a VerifiedScopeCaller<'_>,
            _call: &'a CanonicalCall,
        ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
            Box::pin(async { Ok(ToolScopeEvaluation::NoMatch) })
        }
    }

    /// The trait's default scope answer would hide a bound policy's own, so the late gateway
    /// forwards it, and refuses as unavailable until it is bound.
    #[tokio::test]
    async fn the_late_gateway_forwards_the_tool_scope() {
        let slot = Arc::new(GatewaySlot::default());
        let gateway = LateGateway(Arc::clone(&slot));
        let session = "00000000-0000-4000-8000-000000000001";
        let ctx = CallContext::new(session, None);
        let caller = VerifiedScopeCaller::fixture(session, session, session);
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture-tool".to_owned(),
            arguments: Map::new(),
        };

        let unbound = gateway.evaluate_tool_scope(&ctx, &caller, &call).await;
        assert!(
            matches!(unbound, Err(PolicyError::Unavailable)),
            "{unbound:?}"
        );
        slot.fill(Arc::new(Scoped));
        let bound = gateway.evaluate_tool_scope(&ctx, &caller, &call).await;
        assert!(
            matches!(bound, Ok(ToolScopeEvaluation::NoMatch)),
            "{bound:?}"
        );
    }
}
