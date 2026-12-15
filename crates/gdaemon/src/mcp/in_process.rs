//! The daemon's in-process dispatcher: a native family calls another family's tool through
//! the live `NativeTools` table, under a receipt the gateway minted for the verified
//! invocation it serves.
//!
//! A receipt is private to this module: only the gateway's mint functions make one, and only
//! this dispatcher reads one. The carrier a context holds is a weak lease on it, so the
//! receipt ends with the `BoundDispatch` its invocation owns. A call selects its backend
//! from the table and runs it once: Native through `intercept::invoke`, Proxy as one
//! undecided compatibility call. Neither leg runs the rule pass, the after callback or
//! offload, and neither retries.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use axum::http::Request;
use axum::http::request::Parts;
use gobby_core::admission::{
    self, Admission, Caller, DispatchAuthority, InProcessDispatch, InProcessDispatchError,
};
use gobby_core::family::FamilyContext;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use super::authority::{AuthorityClass, AuthorizedScope, DaemonOwnedAuthority};
use super::call_tool;
use super::compat_client::{CallReq, CompatError};
use super::intercept::{self, Invoked, NativeTools};
use super::registry_hook::NativeToolsSlot;
use super::routing::Dispatch;
use crate::front_door::internal_call::VerifiedCredential;

/// What the gateway verified for one invocation. It has no `Debug` and no serde, because it
/// holds the outbound credential.
struct Receipt {
    caller: ToolCaller,
    principal: Option<String>,
    session_id: Option<String>,
    project_id: Option<String>,
    dispatch_project_id: Option<String>,
    outbound: Outbound,
    /// Set when the invocation ends. A call admitted after that is refused, whoever still
    /// holds the receipt for an earlier call in flight.
    ended: AtomicBool,
}

/// How a Proxy call proves the receipt's caller to the compatibility endpoint.
enum Outbound {
    Credential(VerifiedCredential),
    DaemonOwned(DaemonOwnedAuthority),
}

/// A carrier's hold on its receipt.
struct Lease(Weak<Receipt>);

#[cfg(test)]
fn dispatch_tool_scope(
    _authority: &DispatchAuthority,
) -> Option<gobby_workflows::definitions::ToolScope> {
    None
}

/// The dispatch authority of one verified invocation. Dropping it ends the invocation: the
/// carrier it lent out, and every clone of that carrier, stops authorizing.
pub(crate) struct BoundDispatch {
    receipt: Arc<Receipt>,
    authority: DispatchAuthority,
}

impl Drop for BoundDispatch {
    fn drop(&mut self) {
        self.receipt.ended.store(true, Ordering::Release);
    }
}

impl BoundDispatch {
    fn mint(scope: &AuthorizedScope, outbound: Outbound) -> Self {
        let authority = scope.authority();
        let receipt = Arc::new(Receipt {
            caller: authority.tool_caller(),
            principal: intercept::authority_principal(authority),
            session_id: scope.session_id().map(str::to_owned),
            project_id: scope.project_id().map(str::to_owned),
            dispatch_project_id: scope.dispatch_project_id().map(str::to_owned),
            outbound,
            ended: AtomicBool::new(false),
        });
        let authority = DispatchAuthority::new(Lease(Arc::downgrade(&receipt)));
        Self { receipt, authority }
    }

    /// The carrier a nested call presents.
    pub(crate) fn authority(&self) -> &DispatchAuthority {
        &self.authority
    }
}

/// Mints the dispatch authority of the verified request `parts`, whose admission the
/// gateway authorized under `scope`. A confined browser caller is refused 403
/// `browser_authority_refused` on every method, break-glass has no outbound form, and any
/// other caller with no in-process form, or a scope of another class, mints nothing.
pub(crate) fn bind_verified_dispatch(
    parts: &Parts,
    scope: &AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    let Admission::Admitted(caller) = admission::of(parts) else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    let (class, credential) = match (caller, parts.extensions.get::<VerifiedCredential>()) {
        (Caller::BrowserConfined(_), _) => {
            return Err(InProcessDispatchError::Refused {
                status: 403,
                code: "browser_authority_refused",
            });
        }
        (Caller::BreakGlass, _) => return Err(InProcessDispatchError::NoOutboundForm),
        (Caller::ApiKey { .. }, Some(credential @ VerifiedCredential::ApiKey(_))) => {
            (AuthorityClass::ApiKey, credential)
        }
        (Caller::Browser { .. }, Some(credential @ VerifiedCredential::BrowserCookie(_))) => {
            (AuthorityClass::Browser, credential)
        }
        (Caller::Agent(_), Some(credential @ VerifiedCredential::Bearer { .. })) => {
            (AuthorityClass::Agent, credential)
        }
        (
            Caller::ApiKey { .. }
            | Caller::Browser { .. }
            | Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
            _,
        ) => return Err(InProcessDispatchError::Unauthorized),
    };
    if scope.authority().class() != class {
        return Err(InProcessDispatchError::Unauthorized);
    }
    Ok(BoundDispatch::mint(
        scope,
        Outbound::Credential(credential.clone()),
    ))
}

/// Mints the dispatch authority of daemon-owned execution authorized under `scope`.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the daemon-owned producer binds it in a later chunk"
    )
)]
pub(crate) fn bind_daemon_owned(
    scope: AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    let Some(owned) = scope.authority().daemon_owned_authority().cloned() else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    Ok(BoundDispatch::mint(&scope, Outbound::DaemonOwned(owned)))
}

/// The dispatcher over the daemon's `NativeTools` table, recording native calls in its
/// metrics pool.
pub(crate) struct NativeDispatch {
    slot: NativeToolsSlot,
    metrics: Option<Arc<Pool>>,
}

impl NativeDispatch {
    /// A dispatcher over `tools`, which answers `SeamUnavailable` once they drop.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "serve composes the dispatcher over its slot")
    )]
    pub(crate) fn new(tools: Weak<NativeTools>) -> Self {
        let slot = NativeToolsSlot::default();
        if let Some(tools) = tools.upgrade() {
            slot.fill(&tools);
        }
        Self {
            slot,
            metrics: None,
        }
    }
}

/// The shared dispatcher of the composition `ctx`: the serve slot's table, with native calls
/// recorded in the serve pool. `None` when the composition has no slot.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the hook family composes the dispatcher in a later chunk"
    )
)]
pub(crate) fn shared_dispatch(ctx: &FamilyContext) -> Option<Arc<dyn InProcessDispatch>> {
    let slot = ctx.extension::<NativeToolsSlot>()?;
    Some(Arc::new(NativeDispatch {
        slot: NativeToolsSlot::clone(&slot),
        metrics: ctx.serve_pool(),
    }))
}

impl InProcessDispatch for NativeDispatch {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: Map<String, Value>,
        authority: &'a DispatchAuthority,
    ) -> BoxFut<'a, Result<Value, InProcessDispatchError>> {
        Box::pin(dispatch(
            self.slot.get(),
            self.metrics.as_deref(),
            (server, tool),
            args,
            authority,
        ))
    }
}

/// The slot itself dispatches, recording no native metric.
impl InProcessDispatch for NativeToolsSlot {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: Map<String, Value>,
        authority: &'a DispatchAuthority,
    ) -> BoxFut<'a, Result<Value, InProcessDispatchError>> {
        Box::pin(dispatch(self.get(), None, (server, tool), args, authority))
    }
}

/// Dispatches `server`/`tool` on the backend the table selects, under the receipt
/// `authority` leases.
async fn dispatch(
    tools: Option<Arc<NativeTools>>,
    metrics: Option<&Pool>,
    (server, tool): (&str, &str),
    args: Map<String, Value>,
    authority: &DispatchAuthority,
) -> Result<Value, InProcessDispatchError> {
    let Some(receipt) = authority
        .receipt::<Lease>()
        .and_then(|lease| lease.0.upgrade())
        .filter(|receipt| !receipt.ended.load(Ordering::Acquire))
    else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    let Some(tools) = tools else {
        return Err(InProcessDispatchError::SeamUnavailable);
    };
    match tools.table().dispatch(server, tool) {
        Dispatch::Native(_) => {
            let context = ToolContext {
                session_id: receipt.session_id.clone(),
                project_id: receipt.dispatch_project_id.clone(),
                principal: receipt.principal.clone(),
                caller: Some(receipt.caller.clone()),
                dispatch_authority: Some(authority.clone()),
                ..ToolContext::default()
            };
            let arguments = Value::Object(args);
            match intercept::invoke(tools.registry(), server, tool, context, arguments, metrics)
                .await
            {
                Invoked::Dispatched(result) => Ok(result),
                Invoked::Refused(refusal) => Err(InProcessDispatchError::ArgumentsRefused(refusal)),
            }
        }
        Dispatch::Proxy => proxy(&tools, (server, tool), args, &receipt).await,
    }
}

/// One undecided compatibility call under the receipt's own credential and canonical scope.
async fn proxy(
    tools: &NativeTools,
    (server, tool): (&str, &str),
    args: Map<String, Value>,
    receipt: &Receipt,
) -> Result<Value, InProcessDispatchError> {
    let Some(backend) = tools.proxy() else {
        return Err(InProcessDispatchError::SeamUnavailable);
    };
    let request = CallReq {
        surface: "mcp".to_owned(),
        server_name: server.to_owned(),
        tool_name: tool.to_owned(),
        arguments: Value::Object(args),
        body: None,
        session_id: receipt.session_id.clone(),
        project_id: receipt.project_id.clone(),
        decided: None,
        prepared: None,
        timeout: None,
        cli_internal: false,
    };
    let reply = match &receipt.outbound {
        Outbound::Credential(credential) => {
            let mut inbound = Request::new(()).into_parts().0;
            inbound.extensions.insert(credential.clone());
            backend.client().call(&inbound, request).await
        }
        Outbound::DaemonOwned(owned) => backend.client().call_daemon_owned(owned, request).await,
    };
    let mut reply = reply.map_err(compat_error)?;
    tool_result(std::mem::take(&mut reply.reply))
}

/// The tool result inside the compatibility endpoint's reply envelope, read as the gateway's
/// Proxy leg reads an undecided call's reply: a bound refusal answers as a tool failure, and a
/// dispatched reply must name the call as it ran.
fn tool_result(reply: Value) -> Result<Value, InProcessDispatchError> {
    let Value::Object(mut body) = reply else {
        return Err(InProcessDispatchError::Decode);
    };
    if let Some(refusal) = body.get("refusal").and_then(Value::as_str) {
        return Ok(call_tool::failure(refusal));
    }
    let Some(dispatched) = body.get("dispatched").and_then(Value::as_bool) else {
        return Err(InProcessDispatchError::Decode);
    };
    let result_type = body.get("result_type").and_then(Value::as_str);
    if result_type == Some("too_large") {
        return Err(InProcessDispatchError::TooLarge);
    }
    let names_the_call = body.get("server_name").is_some_and(Value::is_string)
        && body.get("tool_name").is_some_and(Value::is_string)
        && body.get("arguments").is_some_and(Value::is_object);
    if dispatched && !names_the_call {
        return Err(InProcessDispatchError::Decode);
    }
    let call_tool_result = result_type == Some("call_tool_result");
    let mut result = body
        .remove("result")
        .ok_or(InProcessDispatchError::Decode)?;
    if call_tool_result && let Value::Object(map) = &mut result {
        map.retain(|_, value| !value.is_null());
    }
    Ok(result)
}

fn compat_error(error: CompatError) -> InProcessDispatchError {
    match error {
        CompatError::Unavailable => InProcessDispatchError::SeamUnavailable,
        CompatError::Timeout => InProcessDispatchError::Timeout,
        CompatError::DispatchUnknown => InProcessDispatchError::DispatchUnknown,
        CompatError::Status(status, body) => InProcessDispatchError::Status { status, body },
        CompatError::TooLarge => InProcessDispatchError::TooLarge,
        CompatError::Decode => InProcessDispatchError::Decode,
        CompatError::NoOutboundForm => InProcessDispatchError::NoOutboundForm,
    }
}

#[cfg(test)]
#[path = "in_process/tests.rs"]
mod tests;
