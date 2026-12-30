//! Authorization for the after phase of an actually dispatched native tool.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::SessionSlot;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::{CompletionInput, DISPATCH_SCOPE_MISMATCH, Finish};
use crate::front_door::hook_runtime::gateway_slot::GatewaySlot;
use crate::mcp::authority::AuthorizedScope;
use crate::mcp::call_tool::failure;
use crate::mcp::dispatch::{CallContext, CanonicalCall};
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;

/// The answer to a caller authority the after phase refuses, as Python's refusal of it
/// reaches the caller: the policy op refuses with `caller_authority_conflict`
/// (`mcp_policy.py:56`, `:204`, `:213`) and the gateway answers its refused decision with
/// this, the reason code staying inside the op (`preflight.rs`, `intercept.rs`).
fn authority_refused() -> Value {
    failure("policy evaluation refused")
}

/// The answer to a dispatch refused before its handler ran because its scope does not hold.
/// Python has no such check, so this has its own fixed text, and no id.
fn not_dispatched(call: &CanonicalCall) -> Value {
    json!({
        "success": false,
        "error": "the call did not run; dispatch scope mismatch",
        "error_code": DISPATCH_SCOPE_MISMATCH,
        "server_name": call.server,
        "tool_name": call.tool,
    })
}

#[derive(Clone, Copy)]
pub struct AfterOrigin {
    pub(crate) session: Uuid,
    pub(crate) project: Uuid,
    pub(crate) machine: Uuid,
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
    /// The run the session named when `agent_matches` was decided.
    pub(crate) agent_run_id: Option<Uuid>,
    /// Whether the verified caller is the stored session's own agent, decided with the origin.
    /// It holds only while the session names the same run.
    pub(crate) agent_matches: bool,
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
        context: &'a CallContext,
        scope: &'a AuthorizedScope,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<AfterOrigin>, NativeAfterFailure>>;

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

    pub(super) async fn arm(
        slot: &GatewaySlot,
        finish: &Finish<'_>,
    ) -> Result<Option<Self>, Value> {
        Self::arm_with(slot.native_after(), finish).await
    }

    /// Arms `driver` for `finish` before its handler runs, so every refusal here answers a
    /// call that did not run.
    pub(super) async fn arm_with(
        driver: Option<Arc<dyn NativeAfter>>,
        finish: &Finish<'_>,
    ) -> Result<Option<Self>, Value> {
        let context = finish.context;
        let Some(driver) = driver else {
            return if context.operator_after.is_some() {
                Ok(None)
            } else {
                Err(failure("policy evaluation unavailable"))
            };
        };
        let scope = context
            .authorized_scope
            .get()
            .ok_or_else(|| not_dispatched(finish.fin))?;
        if context.effect_authority.as_ref() != Some(scope.authority())
            || context.native_rewrite_stamp() != Some(finish.fin)
            || scope.check_dispatched(&finish.dispatched_pair).is_err()
        {
            return Err(not_dispatched(finish.fin));
        }
        let deadline = context.policy_deadline(PREFLIGHT_TIMEOUT);
        let origin =
            driver
                .authorize(context, scope, deadline)
                .await
                .map_err(|error| match error {
                    NativeAfterFailure::Authority => authority_refused(),
                    _ => failure("policy evaluation unavailable"),
                })?;
        if origin.is_some() && Instant::now() >= deadline {
            return if context.operator_after.is_some() {
                Ok(None)
            } else {
                Err(failure("policy evaluation unavailable"))
            };
        }
        Ok(origin.map(|origin| Self { driver, origin }))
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
