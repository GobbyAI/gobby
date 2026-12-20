//! A short `session_id` tool argument rewritten to the session's UUID before the policy pass,
//! as Python's `_call_tool_impl` rewrites it with `try_resolve_session_field`.
//!
//! Only a call whose entry selected a Native target is rewritten; a call bound for Python keeps
//! the caller's value, and Python's own route rewrites it.

use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_ref::is_short_form;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

use super::dispatch::{CallContext, PreDispatch};

/// The argument Python's `try_resolve_session_field` rewrites.
const SESSION_ID: &str = "session_id";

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
///
/// The lookup runs in [`Pool::transaction_until`]: its checkout and `BEGIN` end at `not_after`
/// on the client, and each statement runs with the time left as its `lock_timeout` and
/// `statement_timeout`, so the server ends its wait by `not_after` and the call returns with
/// no statement left running. A client-side cut at `not_after` would return while the
/// server still waits.
pub async fn rewrite_until(
    pool: &Pool,
    not_after: Instant,
    project: Option<&str>,
    arguments: &mut Map<String, Value>,
) {
    let Some(Value::String(reference)) = arguments.get(SESSION_ID) else {
        return;
    };
    if !is_short_form(reference) {
        return;
    }
    let reference = reference.clone();
    let project = project.and_then(|project| Uuid::parse_str(project).ok());
    let lookup = pool
        .transaction_until(not_after, None, async |tx| {
            resolve_session_ref(tx, &reference, project).await
        })
        .await;
    match lookup {
        Ok(SessionReference::Found(id)) => {
            arguments.insert(SESSION_ID.to_owned(), Value::String(id.to_string()));
        }
        Ok(_) => {}
        Err(error) => lookup_failed(sqlstate(&error)),
    }
}

/// The SQLSTATE a failed lookup carries, if any.
fn sqlstate(error: &TransactionError) -> Option<&str> {
    match error {
        TransactionError::Server(error) | TransactionError::IndeterminateCommit(error) => {
            error.code().map(|state| state.code())
        }
        _ => None,
    }
}

/// The one line a failed or expired lookup leaves: fixed text and the SQLSTATE (`none` when it
/// carries none), never the reference or an id.
fn lookup_failed(sqlstate: Option<&str>) {
    let sqlstate = sqlstate.unwrap_or("none");
    tracing::warn!(sqlstate = %sqlstate, "session_id argument lookup failed; value kept");
}
