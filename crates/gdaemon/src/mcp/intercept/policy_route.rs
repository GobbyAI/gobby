//! Runs one gateway policy pass and classifies its final target.

use serde_json::Value;

use crate::front_door::hook_runtime::pre_dispatch_failure::FailureKind;
use crate::mcp::call_tool;
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::mcp::routing::{BackendTable, Dispatch};

/// Whether the decision `policy` stamped on `context` still authorizes an effect. A context
/// no stamping policy decided is admitted.
pub(in crate::mcp) fn admits_effect(policy: &dyn PreDispatch, context: &CallContext) -> bool {
    context
        .worker_fence
        .as_ref()
        .is_none_or(|fence| fence.holds())
        && context
            .policy_stamp
            .get()
            .is_none_or(|stamp| policy.admits_effect(stamp))
}

/// The backend a decided call is dispatched by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mcp) enum Target {
    /// In process, through the composed registry.
    Native,
    /// Through the compatibility endpoint.
    Proxy,
}

/// One pass of `policy` over `call` in `context`, under its deadline: the call to dispatch,
/// or the payload that answers instead. A Rewrite whose target is not Native fails closed.
pub(in crate::mcp) async fn policy_pass(
    table: &BackendTable,
    policy: &dyn PreDispatch,
    context: &CallContext,
    call: CanonicalCall,
) -> Result<CanonicalCall, Value> {
    policy_route(table, policy, context, call, false)
        .await
        .map(|(call, _)| call)
}

/// One pass of `policy` over `call` in `context`, under its deadline: the call to dispatch
/// and its backend, or the payload that answers instead. The deadline is one absolute
/// instant, set once on the context before the pass, so the policy hands the same instant
/// to its own transport. The decided names are routed through `table` once more and the
/// policy is never asked again: a Native target is dispatched natively, with a Rewrite's
/// arguments merged over the call's; any other target is dispatched with exactly the
/// decided arguments through the Proxy backend when `proxy` is bound, and fails closed
/// otherwise.
pub(in crate::mcp) async fn policy_route(
    table: &BackendTable,
    policy: &dyn PreDispatch,
    context: &CallContext,
    call: CanonicalCall,
    proxy: bool,
) -> Result<(CanonicalCall, Target), Value> {
    policy_route_where(
        |server, tool| matches!(table.dispatch(server, tool), Dispatch::Native(_)),
        policy,
        context,
        call,
        proxy,
    )
    .await
}

pub(in crate::mcp) async fn policy_route_where(
    native: impl Fn(&str, &str) -> bool,
    policy: &dyn PreDispatch,
    context: &CallContext,
    call: CanonicalCall,
    proxy: bool,
) -> Result<(CanonicalCall, Target), Value> {
    let not_after = *context
        .policy_not_after
        .get_or_init(|| context.policy_deadline(policy.deadline()));
    let decided = tokio::time::timeout_at(not_after, policy.before(context, &call)).await;
    if let Some(attempt) = context.failure_attempt.get() {
        let failure = match &decided {
            Ok(Ok(PolicyOutcome::Deny(_))) => attempt
                .evaluation_error
                .get()
                .copied()
                .map(FailureKind::Evaluation),
            Err(_) => Some(FailureKind::Elapsed),
            _ => None,
        };
        if let Some(kind) = failure {
            let payload = match decided {
                Ok(Ok(PolicyOutcome::Deny(payload))) => payload,
                _ => call_tool::failure("policy evaluation unavailable"),
            };
            let elapsed = matches!(kind, FailureKind::Elapsed);
            let receipt = attempt.offer(kind);
            if let Some(budget) = &context.request_budget {
                budget.publish_reply(&payload, false);
            }
            let reply_at = if elapsed {
                not_after
            } else {
                context
                    .request_budget
                    .as_ref()
                    .and_then(|budget| budget.deadline())
                    .unwrap_or_else(|| attempt.writer.reply_wait_limit())
            };
            return Err(attempt
                .writer
                .settle_reply(receipt, reply_at, payload)
                .await);
        }
        attempt.receipt.take();
    }
    match decided {
        Ok(Ok(PolicyOutcome::Allow)) if native(&call.server, &call.tool) => {
            Ok((call, Target::Native))
        }
        Ok(Ok(PolicyOutcome::Allow)) => Ok((call, Target::Proxy)),
        Ok(Ok(PolicyOutcome::Deny(payload))) => Err(payload),
        Ok(Ok(PolicyOutcome::NativeRewrite { call, scope }))
            if native(&call.server, &call.tool) =>
        {
            context
                .authorize_native_rewrite(&call, *scope)
                .map(|()| (call, Target::Native))
                .map_err(|_| call_tool::failure("policy evaluation refused"))
        }
        Ok(Ok(PolicyOutcome::Rewrite {
            server,
            tool,
            arguments,
        })) => {
            let (arguments, target) = if native(&server, &tool) {
                let mut merged = call.arguments;
                merged.extend(arguments);
                (merged, Target::Native)
            } else if proxy {
                (arguments, Target::Proxy)
            } else {
                return Err(call_tool::failure(format!(
                    "policy rewrote the call to {server}:{tool}, which is not served natively"
                )));
            };
            Ok((
                CanonicalCall {
                    server,
                    tool,
                    arguments,
                },
                target,
            ))
        }
        Ok(Err(PolicyError::Refused) | Ok(PolicyOutcome::NativeRewrite { .. })) => {
            Err(call_tool::failure("policy evaluation refused"))
        }
        Ok(Err(PolicyError::Unavailable)) | Err(_) => {
            Err(call_tool::failure("policy evaluation unavailable"))
        }
    }
}
