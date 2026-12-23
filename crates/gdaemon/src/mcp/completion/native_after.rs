//! Authorization for the after phase of an actually dispatched native tool.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::SessionSlot;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use super::{CompletionInput, Finish, scope_mismatch};
use crate::front_door::hook_runtime::gateway_slot::GatewaySlot;
use crate::mcp::authority::AuthorizedScope;
use crate::mcp::call_tool::failure;
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;

#[derive(Clone, Copy)]
pub struct AfterOrigin {
    pub(crate) session: Uuid,
    pub(crate) project: Uuid,
    pub(crate) machine: Uuid,
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug)]
pub enum NativeAfterFailure {
    Authority,
    Deadline,
    Evaluation,
}

pub struct NativeAfterOutcome {
    pub(crate) mark: bool,
    // Completion can mark before releasing the same admission that ran the step.
    pub(crate) _admission: SessionSlot,
}

pub trait NativeAfter: Send + Sync {
    fn authorize<'a>(
        &'a self,
        scope: &'a AuthorizedScope,
        deadline: Instant,
    ) -> BoxFut<'a, Result<AfterOrigin, NativeAfterFailure>>;

    fn evaluate<'a>(
        &'a self,
        origin: AfterOrigin,
        input: &'a CompletionInput<'_>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<NativeAfterOutcome, NativeAfterFailure>>;
}

/// Owned by the routed leg and consumed once after the handler returns.
pub struct ArmedNativeAfter {
    driver: Arc<dyn NativeAfter>,
    origin: AfterOrigin,
}

impl ArmedNativeAfter {
    #[cfg(test)]
    pub(super) fn fixture(driver: Arc<dyn NativeAfter>, origin: AfterOrigin) -> Self {
        Self { driver, origin }
    }

    pub(super) async fn arm(slot: &GatewaySlot, finish: &Finish<'_>) -> Result<Self, Value> {
        let driver = slot
            .native_after()
            .ok_or_else(|| failure("policy evaluation unavailable"))?;
        let context = finish.context;
        let scope = context
            .authorized_scope
            .get()
            .ok_or_else(|| scope_mismatch(finish.fin))?;
        if context.effect_authority.as_ref() != Some(scope.authority())
            || context.native_rewrite_stamp() != Some(finish.fin)
            || scope.check_dispatched(&finish.dispatched_pair).is_err()
        {
            return Err(scope_mismatch(finish.fin));
        }
        let deadline = context.policy_deadline(PREFLIGHT_TIMEOUT);
        let origin = driver
            .authorize(scope, deadline)
            .await
            .map_err(|error| match error {
                NativeAfterFailure::Authority => scope_mismatch(finish.fin),
                _ => failure("policy evaluation unavailable"),
            })?;
        if Instant::now() >= deadline {
            return Err(failure("policy evaluation unavailable"));
        }
        Ok(Self { driver, origin })
    }

    pub(super) async fn evaluate(
        self,
        input: &CompletionInput<'_>,
    ) -> Result<NativeAfterOutcome, NativeAfterFailure> {
        let deadline = input.context.policy_deadline(PREFLIGHT_TIMEOUT);
        if Instant::now() >= deadline {
            return Err(NativeAfterFailure::Deadline);
        }
        self.driver.evaluate(self.origin, input, deadline).await
    }
}
