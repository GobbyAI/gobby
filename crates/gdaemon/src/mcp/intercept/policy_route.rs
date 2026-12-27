//! Runs one gateway policy pass and classifies its final target.

use serde_json::Value;

use crate::front_door::hook_runtime::pre_dispatch_failure::FailureKind;
use crate::mcp::call_tool;
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};

use super::Target;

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
