//! A tool call that a hook's rules make, as the session the hook is bound to.

use std::sync::Arc;

use gobby_core::admission::{DispatchAuthority, InProcessDispatchError};
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::boxed;
use gobby_workflows::engine::driver::SessionBinding;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::hook_compat::{self, HOOK_NO_CALLER, HookProxyCall};
use super::{
    BoundDispatch, Lease, Outbound, VerifiedScopeCaller, admits, dispatch, external_call,
    invoke_native, requires_memory_write_scope, retain_declared,
};
use crate::mcp::authority::{AuthorizedScope, EffectAuthority};
use crate::mcp::dispatch::{CanonicalCall, InstalledScope, PolicyError};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::mcp::routing::Dispatch;
use crate::mcp::{argument_check, resolve};

/// Runs one tool call that a hook's rules make, as the session the hook is bound to. Its receipt
/// is minted from the stored row and ends with the call, dropped or finished; a row that gives no
/// caller makes no call. Arguments the tool does not declare are stripped
/// (tool_execution.py:556-560). The caller has already refused a remote delivery, and a verified
/// agent that is not the row's.
///
/// `expected_run` is the run, or its absence, that the caller was decided for. A native call
/// whose stored row no longer names it is refused; `None` asks nothing.
///
/// A memory write the table serves Native is classified here by `installed`, as the bound
/// session, on its final arguments and by `deadline`, and its handler gets that classification.
/// An inline hook pass may also carry the verified owner for the authenticated compatibility leg.
/// A server the gateway's own external backend serves is called there, once the row's owner is
/// found live, and never through that leg.
pub(crate) async fn call_for_hook_session(
    db: &Pool,
    slot: &NativeToolsSlot,
    session: &SessionBinding,
    (server, tool): (&str, &str),
    mut args: Map<String, Value>,
    (installed, deadline, expected_run, proxy): (
        &InstalledScope,
        tokio::time::Instant,
        Option<Option<Uuid>>,
        Option<HookProxyCall<'_>>,
    ),
) -> Result<Value, InProcessDispatchError> {
    let tools = slot.get().ok_or(InProcessDispatchError::SeamUnavailable)?;
    let routed = resolve::routed(tools.table(), server, tool);
    let registered = tools.registry().tool(&routed, tool);
    retain_declared(&tools, (&routed, tool), &mut args);
    let external = tools.external_for(&routed);
    if external.is_none()
        && let Some(proxy) = proxy.filter(|proxy| proxy.credential_ttl.is_some())
        && matches!(
            tools.table().resolved_dispatch(&routed, tool),
            Dispatch::Proxy
        )
    {
        let backend = tools
            .proxy()
            .ok_or(InProcessDispatchError::SeamUnavailable)?;
        // Without a schema, pass only what the rule wrote. Ambient fields could be invalid
        // for a tool registered solely by the worker.
        if registered.is_none()
            && let Some(rule_arguments) = proxy.rule_arguments
        {
            args = rule_arguments.clone();
        }
        return hook_compat::call(backend.client(), db, session, (&routed, tool), args, proxy)
            .await;
    }
    let authority = EffectAuthority::hook_session(db, session)
        .await
        .ok_or(InProcessDispatchError::SeamUnavailable)?;
    if let Some(run) = expected_run
        && authority.claimed_run() != run.map(|run| run.to_string()).as_deref()
    {
        return Err(InProcessDispatchError::Refused {
            status: 403,
            code: HOOK_NO_CALLER,
        });
    }
    let (session_id, project_id) = (
        session.session_id.to_string(),
        session.project_id.to_string(),
    );
    let scope = AuthorizedScope::new(
        authority,
        Some(session_id.clone()),
        Some(project_id.clone()),
        Some(project_id.clone()),
    );
    if let Some(external) = external {
        let owned = session.agent_matches
            && hook_compat::live_owner(db, session, proxy.and_then(|proxy| proxy.agent))
                .await
                .is_some();
        if !owned {
            return Err(InProcessDispatchError::Refused {
                status: 403,
                code: HOOK_NO_CALLER,
            });
        }
        let rule_arguments = proxy.and_then(|proxy| proxy.rule_arguments);
        let timeout = proxy.and_then(|proxy| proxy.timeout);
        return external_call::call_rule(
            external,
            scope,
            (&routed, tool),
            args,
            rule_arguments,
            timeout,
        )
        .await;
    }
    let caller = scope.authority().tool_caller();
    let mut bound = BoundDispatch::mint(&scope, caller, Outbound::NativeOnly);
    let native_write = requires_memory_write_scope(&routed, tool)
        && matches!(
            tools.table().resolved_dispatch(&routed, tool),
            Dispatch::Native(_)
        );
    if !native_write {
        return boxed(|| {
            dispatch(
                Some(tools),
                Some(db),
                (server, tool),
                args,
                bound.authority(),
            )
        })
        .await;
    }
    // The handler's own inject is then a no-op, so the classified call is the call it runs.
    if let Some(registered) = registered {
        argument_check::inject(
            &mut args,
            registered.input_schema(),
            Some(&session_id),
            Some(&project_id),
        );
    }
    let call = CanonicalCall {
        server: routed.clone(),
        tool: tool.to_owned(),
        arguments: args.clone(),
    };
    let run = match scope.authority().tool_caller() {
        ToolCaller::Agent { agent_run_id, .. } => agent_run_id,
        ToolCaller::Session { .. }
        | ToolCaller::ApiKey { .. }
        | ToolCaller::Browser { .. }
        | ToolCaller::DaemonOwned { .. } => None,
    };
    let machine = session.machine_id.to_string();
    let caller = VerifiedScopeCaller {
        session_id: &session_id,
        project_id: &project_id,
        machine_id: &machine,
        run_id: run.as_deref(),
    };
    let tool_scope =
        match tokio::time::timeout_at(deadline, installed.memory_write_scope(&caller, &call)).await
        {
            Ok(Ok(tool_scope)) => tool_scope,
            Ok(Err(PolicyError::Refused)) => return Err(InProcessDispatchError::Unauthorized),
            Ok(Err(PolicyError::Unavailable)) | Err(_) => {
                return Err(InProcessDispatchError::SeamUnavailable);
            }
        };
    if tokio::time::Instant::now() >= deadline {
        return Err(InProcessDispatchError::SeamUnavailable);
    }
    if !admits(tool_scope, &call) {
        return Err(InProcessDispatchError::Unauthorized);
    }
    bound.authority = DispatchAuthority::new(Lease(
        Arc::downgrade(&bound.receipt),
        Some((call, tool_scope)),
    ));
    boxed(|| {
        invoke_native(
            &tools,
            Some(db),
            (&routed, tool),
            args,
            &bound.receipt,
            bound.authority().clone(),
        )
    })
    .await
}
