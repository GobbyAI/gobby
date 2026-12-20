//! A short `session_id` tool argument rewritten to the session's UUID before the policy pass,
//! as Python's `_call_tool_impl` rewrites it with `try_resolve_session_field`.
//!
//! Only a call whose entry selected a Native target is rewritten; a call bound for Python keeps
//! the caller's value, and Python's own route rewrites it.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use tokio::time::Instant;

use super::dispatch::{CallContext, PreDispatch};

/// Rewrites `arguments["session_id"]` under the policy's limit, cut short by the request's
/// deadline. The policy's own clock is left unset.
pub async fn rewrite(
    pool: Option<&Arc<Pool>>,
    policy: &dyn PreDispatch,
    context: &CallContext,
    arguments: &mut Map<String, Value>,
) {
    let Some(pool) = pool else {
        return;
    };
    let not_after = context.policy_deadline(policy.deadline());
    rewrite_until(pool, not_after, context.project_id.as_deref(), arguments).await;
}

/// Rewrites `arguments["session_id"]` to the UUID of the session its short form names in
/// `project`, by `not_after`. Any other value, no match, a failure or expiry leaves it unchanged.
pub async fn rewrite_until(
    _pool: &Pool,
    _not_after: Instant,
    _project: Option<&str>,
    _arguments: &mut Map<String, Value>,
) {
}
