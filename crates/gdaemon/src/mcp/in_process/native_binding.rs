//! Binds native dispatch receipts and checks the invocation's write scope.

use std::sync::Arc;

use axum::http::request::Parts;
use gobby_core::admission::{self, Admission, Caller, DispatchAuthority};
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::{
    BoundDispatch, Lease, VerifiedScopeCaller, admits, requires_memory_write_scope,
    verified_outbound,
};
use crate::mcp::authority::AuthorizedScope;
use crate::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PreDispatch, ToolScopeEvaluation,
};
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;

/// The caller a native handler of this call is given: the verified credential's own.
///
/// A rebind, such as a `/clear`, replaces a run's session while the pane keeps the run's token,
/// which still names the replaced one. When the call is admitted for another session, that
/// session is the caller only as the run's live recorded successor, read again for this call;
/// any other session, or an unanswered read, gets no caller.
async fn native_caller(
    inbound: &Parts,
    context: &CallContext,
    scope: &AuthorizedScope,
    pool: Option<&Pool>,
) -> Result<ToolCaller, PolicyError> {
    let mut caller = scope.authority().tool_caller();
    let (Admission::Admitted(Caller::Agent(claims)), Some(session)) =
        (admission::of(inbound), scope.session_id())
    else {
        return Ok(caller);
    };
    if session == claims.session_id {
        return Ok(caller);
    }
    let id = |value: &str| Uuid::parse_str(value).map_err(|_| PolicyError::Refused);
    let pool = pool.ok_or(PolicyError::Refused)?;
    let project = id(scope.project_id().ok_or(PolicyError::Refused)?)?;
    let dispatch_project = id(scope.dispatch_project_id().ok_or(PolicyError::Refused)?)?;
    let named = (id(session)?, project, id(&claims.machine_id)?);
    let deadline = context
        .policy_not_after
        .get()
        .copied()
        .unwrap_or_else(|| context.policy_deadline(PREFLIGHT_TIMEOUT));
    let succeeds = tokio::time::timeout_at(
        deadline,
        scope
            .authority()
            .binds_run_successor(pool, named, dispatch_project),
    )
    .await
    .map_err(|_| PolicyError::Unavailable)?;
    match &mut caller {
        ToolCaller::Agent { session_id, .. } if succeeds => {
            session.clone_into(session_id);
            Ok(caller)
        }
        _ => Err(PolicyError::Refused),
    }
}

/// Binds the ordinary receipt and evaluates scope for this native invocation's final call.
/// `pool` answers whether a session the credential does not name is its run's successor.
pub(in crate::mcp) async fn bind_native_dispatch(
    inbound: &Parts,
    context: &CallContext,
    call: &CanonicalCall,
    policy: Option<&dyn PreDispatch>,
    pool: Option<&Pool>,
) -> Result<Option<BoundDispatch>, PolicyError> {
    let requires_scope = requires_memory_write_scope(&call.server, &call.tool);
    let Some((scope, outbound)) = context.authorized_scope.get().and_then(|scope| {
        verified_outbound(inbound, scope)
            .ok()
            .map(|outbound| (scope, outbound))
    }) else {
        return if requires_scope {
            Err(PolicyError::Refused)
        } else {
            Ok(None)
        };
    };
    let caller = native_caller(inbound, context, scope, pool).await?;
    let mut bound = BoundDispatch::mint(scope, caller, outbound);
    let admission = admission::of(inbound);
    if requires_scope
        && matches!(
            &admission,
            Admission::Admitted(Caller::ApiKey { .. } | Caller::Browser { .. })
        )
    {
        if context.effect_authority.as_ref() != Some(scope.authority()) {
            return Err(PolicyError::Refused);
        }
        let tool_scope = match (policy, scope.session_id(), scope.project_id(), &admission) {
            (None, None, _, _) => ToolScopeEvaluation::NoMatch,
            // A signed-in browser may name a target project other than its session's.
            (
                None,
                Some(session_id),
                Some(project_id),
                Admission::Admitted(Caller::Browser { .. }),
            ) if scope.dispatch_project_id().is_some()
                && context.session_id == session_id
                && context.project_id.as_deref() == Some(project_id) =>
            {
                ToolScopeEvaluation::NoMatch
            }
            (
                Some(policy),
                Some(session_id),
                Some(project_id),
                Admission::Admitted(Caller::ApiKey { machine_id, .. }),
            ) if scope.dispatch_project_id() == Some(project_id)
                && context.session_id == session_id
                && context.project_id.as_deref() == Some(project_id) =>
            {
                let caller = VerifiedScopeCaller {
                    session_id,
                    project_id,
                    machine_id,
                    run_id: None,
                };
                let deadline = *context.policy_not_after.get().ok_or(PolicyError::Refused)?;
                evaluate_write_scope(policy, context, &caller, call, deadline).await?
            }
            _ => return Err(PolicyError::Refused),
        };
        if !admits(tool_scope, call) {
            return Err(PolicyError::Refused);
        }
        bound.authority = DispatchAuthority::new(Lease(
            Arc::downgrade(&bound.receipt),
            Some((call.clone(), tool_scope)),
        ));
        return Ok(Some(bound));
    }
    if let (Some(policy), Some(deadline), Admission::Admitted(Caller::Agent(claims))) =
        (policy, context.policy_not_after.get(), admission)
        && let ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. } =
            &bound.receipt.caller
        && context.effect_authority.as_ref() == Some(scope.authority())
        && context.session_id == *session_id
        && context.project_id.as_deref() == Some(claims.project_id.as_str())
        && scope.session_id() == Some(session_id.as_str())
        && scope.project_id() == Some(claims.project_id.as_str())
        && scope.dispatch_project_id() == Some(claims.project_id.as_str())
    {
        let caller = VerifiedScopeCaller {
            session_id,
            project_id: &claims.project_id,
            machine_id: &claims.machine_id,
            run_id: claims.agent_run_id.as_deref(),
        };
        let tool_scope = evaluate_write_scope(policy, context, &caller, call, *deadline).await?;
        if admits(tool_scope, call) {
            bound.authority = DispatchAuthority::new(Lease(
                Arc::downgrade(&bound.receipt),
                Some((call.clone(), tool_scope)),
            ));
            return Ok(Some(bound));
        }
    }
    if requires_scope {
        Err(PolicyError::Refused)
    } else {
        Ok(Some(bound))
    }
}

async fn evaluate_write_scope(
    policy: &dyn PreDispatch,
    context: &CallContext,
    caller: &VerifiedScopeCaller<'_>,
    call: &CanonicalCall,
    deadline: tokio::time::Instant,
) -> Result<ToolScopeEvaluation, PolicyError> {
    let tool_scope =
        tokio::time::timeout_at(deadline, policy.evaluate_tool_scope(context, caller, call))
            .await
            .map_err(|_| PolicyError::Unavailable)??;
    if tokio::time::Instant::now() >= deadline {
        return Err(PolicyError::Unavailable);
    }
    Ok(tool_scope)
}
