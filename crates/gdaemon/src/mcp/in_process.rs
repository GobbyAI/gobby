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
use gobby_memory::{MemoryFamily, MemoryWritePolicy};
use gobby_workflows::definitions::ToolScope;
use gobby_workflows::engine::driver::SessionBinding;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::authority::{AuthorityClass, AuthorizedScope, DaemonOwnedAuthority, EffectAuthority};
use super::call_tool;
use super::compat_client::{CallReq, CompatClient, CompatError};
use super::dispatch::{
    CallContext, CanonicalCall, InstalledScope, PolicyError, PreDispatch, ToolScopeEvaluation,
};
use super::intercept::{self, Invoked, NativeTools};
use super::preflight::PREFLIGHT_TIMEOUT;
use super::registry_hook::NativeToolsSlot;
use super::routing::Dispatch;
use crate::front_door::internal_call::VerifiedCredential;

pub mod config;
mod decisions;
pub use decisions::DecisionsFamily;
mod hook_compat;
pub(crate) use hook_compat::{DEFAULT_CREDENTIAL_TTL, HOOK_NO_CALLER, HookProxyCall};
pub mod memory;
pub mod review_learning;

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
    /// No credential proves this caller outside the daemon, so its receipt serves native tools
    /// only: a Proxy call is unavailable before any frame is sent.
    NativeOnly,
}

/// A carrier's hold on its receipt.
/// Carries invocation identity and the classification for an exact canonical call, if present.
struct Lease(Weak<Receipt>, Option<(CanonicalCall, ToolScopeEvaluation)>);

/// Authority for a terminal tool to recheck the admitted API-key caller under its binding lock.
pub(crate) struct ApiKeyDispatchCaller {
    receipt: Arc<Receipt>,
    pub(crate) session: Uuid,
    pub(crate) project: Option<Uuid>,
    pub(crate) user: Uuid,
}

impl ApiKeyDispatchCaller {
    pub(crate) fn from_context(ctx: &ToolContext) -> Option<Self> {
        let ToolCaller::ApiKey { user_id } = ctx.caller.as_ref()? else {
            return None;
        };
        let session = ctx.session_id.as_deref()?;
        let lease = ctx.dispatch_authority.as_ref()?.receipt::<Lease>()?;
        let receipt = lease.0.upgrade()?;
        if !matches!(&receipt.caller, ToolCaller::ApiKey { user_id: admitted } if admitted == user_id)
            || !matches!(
                &receipt.outbound,
                Outbound::Credential(VerifiedCredential::ApiKey(_))
            )
            || receipt.session_id.as_deref() != Some(session)
            || receipt.ended.load(Ordering::Acquire)
        {
            return None;
        }
        let project = receipt
            .project_id
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .ok()?;
        Some(Self {
            receipt,
            session: Uuid::parse_str(session).ok()?,
            project,
            user: Uuid::parse_str(user_id).ok()?,
        })
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.receipt.ended.load(Ordering::Acquire)
    }
}

/// Reads the restriction for the admitted session, project and final normalized call.
/// The dispatch must retain its `BoundDispatch` through the authorized use.
pub fn dispatch_tool_scope(
    authority: &DispatchAuthority,
    session_id: &str,
    project_id: &str,
    call: &CanonicalCall,
) -> Option<ToolScope> {
    let (_, scope) = classified_receipt(authority, session_id, project_id, call)?;
    (scope == ToolScopeEvaluation::Decision(ToolScope::Restrict)).then_some(ToolScope::Restrict)
}

/// The project and caller bound to a live native invocation.
pub(super) fn admitted_tool_project(context: &ToolContext) -> Option<(Uuid, &ToolCaller)> {
    let caller = context.caller.as_ref()?;
    let project = context.project_id.as_deref()?;
    let lease = context.dispatch_authority.as_ref()?.receipt::<Lease>()?;
    let receipt = lease.0.upgrade()?;
    if &receipt.caller != caller
        || receipt.session_id != context.session_id
        || receipt.dispatch_project_id.as_deref() != Some(project)
        || receipt.ended.load(Ordering::Acquire)
    {
        return None;
    }
    let project = Uuid::parse_str(project).ok()?;
    if let ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } = caller
        && Uuid::parse_str(project_id).ok() != Some(project)
    {
        return None;
    }
    Some((project, caller))
}

fn classified_receipt(
    authority: &DispatchAuthority,
    session_id: &str,
    project_id: &str,
    call: &CanonicalCall,
) -> Option<(Arc<Receipt>, ToolScopeEvaluation)> {
    let lease = authority.receipt::<Lease>()?;
    let (classified_call, scope) = lease.1.as_ref()?;
    let receipt = lease.0.upgrade()?;
    (classified_call == call
        && receipt.session_id.as_deref() == Some(session_id)
        && receipt.project_id.as_deref() == Some(project_id)
        && receipt.dispatch_project_id.as_deref() == Some(project_id)
        && !receipt.ended.load(Ordering::Acquire))
    .then_some((receipt, *scope))
}

pub(crate) fn memory_write_policy(
    context: &ToolContext,
    call: &CanonicalCall,
) -> Result<MemoryWritePolicy, PolicyError> {
    let caller = context.caller.as_ref().ok_or(PolicyError::Refused)?;
    let (session_id, project_id) = match caller {
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        } => (session_id.as_str(), project_id.as_str()),
        // A pipeline step: the run session the gateway dispatched it for, in the project of
        // the run fact its launcher carries.
        ToolCaller::DaemonOwned { launcher } => {
            let fact = launcher.run_fact().ok_or(PolicyError::Refused)?;
            let session = context
                .session_id
                .as_deref()
                .filter(|session| !session.is_empty())
                .ok_or(PolicyError::Refused)?;
            (session, fact.project_id())
        }
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => {
            return Err(PolicyError::Refused);
        }
    };
    if context.session_id.as_deref() != Some(session_id)
        || context.project_id.as_deref() != Some(project_id)
    {
        return Err(PolicyError::Refused);
    }
    let authority = context
        .dispatch_authority
        .as_ref()
        .ok_or(PolicyError::Refused)?;
    let (receipt, scope) =
        classified_receipt(authority, session_id, project_id, call).ok_or(PolicyError::Refused)?;
    if &receipt.caller != caller {
        return Err(PolicyError::Refused);
    }
    match scope {
        ToolScopeEvaluation::NoMatch => Ok(MemoryWritePolicy::Compiled),
        ToolScopeEvaluation::Decision(ToolScope::Restrict) => Ok(MemoryWritePolicy::Restrict),
        ToolScopeEvaluation::Decision(ToolScope::VisibleGlobal) => {
            visible_global_memory_policy(call).ok_or(PolicyError::Refused)
        }
        ToolScopeEvaluation::NotEvaluated => Err(PolicyError::Refused),
    }
}

fn visible_global_memory_policy(call: &CanonicalCall) -> Option<MemoryWritePolicy> {
    if call.server != "gobby-memory" {
        return None;
    }
    MemoryWritePolicy::visible_global_for(&call.tool)
}

/// Execute a native Memory write using the classification of this exact live call.
/// The Memory family resolves the write tool and owns its transaction.
pub async fn dispatch_memory_write(
    memory: &MemoryFamily,
    context: &ToolContext,
    call: &CanonicalCall,
) -> Result<Option<Value>, PolicyError> {
    if call.server != "gobby-memory" {
        return Err(PolicyError::Refused);
    }
    let policy = memory_write_policy(context, call)?;
    Ok(memory
        .write_tool_with_policy(
            &call.tool,
            context,
            Value::Object(call.arguments.clone()),
            policy,
        )
        .await)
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
    fn mint(scope: &AuthorizedScope, caller: ToolCaller, outbound: Outbound) -> Self {
        let authority = scope.authority();
        let receipt = Arc::new(Receipt {
            caller,
            principal: intercept::authority_principal(authority),
            session_id: scope.session_id().map(str::to_owned),
            project_id: scope.project_id().map(str::to_owned),
            dispatch_project_id: scope.dispatch_project_id().map(str::to_owned),
            outbound,
            ended: AtomicBool::new(false),
        });
        let authority = DispatchAuthority::new(Lease(Arc::downgrade(&receipt), None));
        Self { receipt, authority }
    }

    /// The carrier a nested call presents.
    pub(crate) fn authority(&self) -> &DispatchAuthority {
        &self.authority
    }

    /// The caller this invocation was bound for.
    pub(super) fn caller(&self) -> &ToolCaller {
        &self.receipt.caller
    }
}

/// Canonical agent identity carried by a verified native invocation.
pub struct VerifiedScopeCaller<'a> {
    session_id: &'a str,
    project_id: &'a str,
    machine_id: &'a str,
    run_id: Option<&'a str>,
}

impl<'a> VerifiedScopeCaller<'a> {
    pub(super) fn ids(&self) -> (&'a str, &'a str, &'a str) {
        (self.session_id, self.project_id, self.machine_id)
    }

    pub(super) fn run_id(&self) -> Option<&'a str> {
        self.run_id
    }

    #[cfg(test)]
    pub(crate) fn fixture(session_id: &'a str, project_id: &'a str, machine_id: &'a str) -> Self {
        Self {
            session_id,
            project_id,
            machine_id,
            run_id: None,
        }
    }
}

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
pub(super) async fn bind_native_dispatch(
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
    if let (Some(policy), Some(deadline), Admission::Admitted(Caller::Agent(claims))) = (
        policy,
        context.policy_not_after.get(),
        admission::of(inbound),
    ) && let ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. } =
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
        let tool_scope = tokio::time::timeout_at(
            *deadline,
            policy.evaluate_tool_scope(context, &caller, call),
        )
        .await
        .map_err(|_| PolicyError::Unavailable)??;
        if tokio::time::Instant::now() >= *deadline {
            return Err(PolicyError::Unavailable);
        }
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

/// Whether the evaluation `tool_scope` of `call` admits it, and so is stamped on its lease.
fn admits(tool_scope: ToolScopeEvaluation, call: &CanonicalCall) -> bool {
    matches!(
        tool_scope,
        ToolScopeEvaluation::NoMatch | ToolScopeEvaluation::Decision(ToolScope::Restrict)
    ) || (tool_scope == ToolScopeEvaluation::Decision(ToolScope::VisibleGlobal)
        && visible_global_memory_policy(call).is_some())
}

pub(super) fn requires_memory_write_scope(server: &str, tool: &str) -> bool {
    server == "gobby-memory" && MemoryFamily::is_write_tool(tool)
}

/// Mints the dispatch authority of the verified request `parts`, whose admission the
/// gateway authorized under `scope`. A confined browser caller is refused 403
/// `browser_authority_refused` on every method, break-glass has no outbound form, and any
/// other caller with no in-process form, or a scope of another class, mints nothing.
/// Test-only: a request binds through `bind_native_dispatch`.
#[cfg(test)]
pub(crate) fn bind_verified_dispatch(
    parts: &Parts,
    scope: &AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    let outbound = verified_outbound(parts, scope)?;
    Ok(BoundDispatch::mint(
        scope,
        scope.authority().tool_caller(),
        outbound,
    ))
}

/// The verified credential of `parts`, when it is of the class `scope` was authorized for.
fn verified_outbound(
    parts: &Parts,
    scope: &AuthorizedScope,
) -> Result<Outbound, InProcessDispatchError> {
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
    Ok(Outbound::Credential(credential.clone()))
}

/// Mints the dispatch authority of daemon-owned execution authorized under `scope`.
pub(crate) fn bind_daemon_owned(
    scope: AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    let Some(owned) = scope.authority().daemon_owned_authority().cloned() else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    let caller = scope.authority().tool_caller();
    Ok(BoundDispatch::mint(
        &scope,
        caller,
        Outbound::DaemonOwned(owned),
    ))
}

/// Runs one tool call that a hook's rules make, as the session the hook is bound to. Its receipt
/// is minted from the stored row and ends with the call, dropped or finished; a row that gives no
/// caller makes no call. Arguments the tool does not declare are stripped
/// (tool_execution.py:556-560). The caller has already refused a remote delivery, and a verified
/// agent that is not the row's.
///
/// A memory write the table serves Native is classified here by `installed`, as the bound
/// session, on its final arguments and by `deadline`, and its handler gets that classification.
/// An inline hook pass may also carry the verified owner for the authenticated compatibility leg.
pub(crate) async fn call_for_hook_session(
    db: &Pool,
    slot: &NativeToolsSlot,
    session: &SessionBinding,
    (server, tool): (&str, &str),
    mut args: Map<String, Value>,
    (installed, deadline, proxy): (
        &InstalledScope,
        tokio::time::Instant,
        Option<HookProxyCall<'_>>,
    ),
) -> Result<Value, InProcessDispatchError> {
    let tools = slot.get().ok_or(InProcessDispatchError::SeamUnavailable)?;
    let routed = super::resolve::routed(tools.table(), server, tool);
    let registered = tools.registry().tool(&routed, tool);
    if let Some(registered) = registered {
        let declared = registered
            .input_schema()
            .get("properties")
            .and_then(Value::as_object);
        args.retain(|name, _| declared.is_some_and(|declared| declared.contains_key(name)));
    }
    if let Some(proxy) = proxy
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
    let caller = scope.authority().tool_caller();
    let mut bound = BoundDispatch::mint(&scope, caller, Outbound::NativeOnly);
    let native_write = requires_memory_write_scope(&routed, tool)
        && matches!(
            tools.table().resolved_dispatch(&routed, tool),
            Dispatch::Native(_)
        );
    if !native_write {
        return dispatch(
            Some(tools),
            Some(db),
            (server, tool),
            args,
            bound.authority(),
        )
        .await;
    }
    // The handler's own inject is then a no-op, so the classified call is the call it runs.
    if let Some(registered) = registered {
        super::argument_check::inject(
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
    invoke_native(
        &tools,
        Some(db),
        (&routed, tool),
        args,
        &bound.receipt,
        bound.authority().clone(),
    )
    .await
}

/// Binds a pipeline step's memory write under its daemon-owned scope: the run fact its
/// launcher carries, the step's session and project, and the policy pass's own deadline.
///
/// The scope is evaluated for the run session in the run's project, on this daemon's own
/// machine, with no agent run, and admitted on the outcomes `bind_native_dispatch` admits.
/// A scope without a run fact, a session or a deadline, or whose project is not the run's,
/// is refused; an evaluation still unanswered at the deadline is unavailable. Generic
/// nested dispatch never reaches this path.
pub(crate) async fn bind_daemon_owned_step(
    context: &CallContext,
    call: &CanonicalCall,
    policy: &dyn PreDispatch,
) -> Result<BoundDispatch, PolicyError> {
    let scope = context.authorized_scope.get().ok_or(PolicyError::Refused)?;
    if context.effect_authority.as_ref() != Some(scope.authority()) {
        return Err(PolicyError::Refused);
    }
    let ToolCaller::DaemonOwned { launcher } = scope.authority().tool_caller() else {
        return Err(PolicyError::Refused);
    };
    let fact = launcher.run_fact().ok_or(PolicyError::Refused)?;
    let session = scope
        .session_id()
        .filter(|session| !session.is_empty() && *session == context.session_id)
        .ok_or(PolicyError::Refused)?;
    let project = fact.project_id();
    if context.project_id.as_deref() != Some(project)
        || scope.project_id() != Some(project)
        || scope.dispatch_project_id() != Some(project)
    {
        return Err(PolicyError::Refused);
    }
    let deadline = *context.policy_not_after.get().ok_or(PolicyError::Refused)?;
    let machine = gobby_core::machine::read_local_machine_id().map_err(|_| PolicyError::Refused)?;
    let mut bound = bind_daemon_owned(scope.clone()).map_err(|_| PolicyError::Refused)?;
    let caller = VerifiedScopeCaller {
        session_id: session,
        project_id: project,
        machine_id: &machine,
        run_id: None,
    };
    let tool_scope =
        tokio::time::timeout_at(deadline, policy.evaluate_tool_scope(context, &caller, call))
            .await
            .map_err(|_| PolicyError::Unavailable)??;
    if tokio::time::Instant::now() >= deadline {
        return Err(PolicyError::Unavailable);
    }
    if admits(tool_scope, call) {
        bound.authority = DispatchAuthority::new(Lease(
            Arc::downgrade(&bound.receipt),
            Some((call.clone(), tool_scope)),
        ));
        return Ok(bound);
    }
    Err(PolicyError::Refused)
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
        let tools = self.slot.get();
        if refuses_nested(tools.as_deref(), (server, tool)) {
            return Box::pin(async { Err(InProcessDispatchError::Unauthorized) });
        }
        Box::pin(dispatch(
            tools,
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
        let tools = self.get();
        if refuses_nested(tools.as_deref(), (server, tool)) {
            return Box::pin(async { Err(InProcessDispatchError::Unauthorized) });
        }
        Box::pin(dispatch(tools, None, (server, tool), args, authority))
    }
}

/// A nested call reaches a native tool only when the routed registration declares it
/// read-only and nested-callable; an unregistered native entry is refused too. A proxied tool keeps its worker's
/// own policy, and absent tools are left to `dispatch`, which answers `SeamUnavailable`.
fn refuses_nested(tools: Option<&NativeTools>, (server, tool): (&str, &str)) -> bool {
    tools.is_some_and(|tools| {
        let server = super::resolve::routed(tools.table(), server, tool);
        matches!(
            tools.table().resolved_dispatch(&server, tool),
            Dispatch::Native(_)
        ) && !tools
            .registry()
            .tool(&server, tool)
            .is_some_and(|registration| registration.read_only() && registration.nested_callable())
    })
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
    let Some(lease) = authority.receipt::<Lease>() else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    let Some(receipt) = lease
        .0
        .upgrade()
        .filter(|receipt| !receipt.ended.load(Ordering::Acquire))
    else {
        return Err(InProcessDispatchError::Unauthorized);
    };
    let Some(tools) = tools else {
        return Err(InProcessDispatchError::SeamUnavailable);
    };
    let server = &super::resolve::routed(tools.table(), server, tool);
    match tools.table().resolved_dispatch(server, tool) {
        // This path does not evaluate the nested call's own policy.
        Dispatch::Native(_) if requires_memory_write_scope(server, tool) => {
            Err(InProcessDispatchError::Unauthorized)
        }
        Dispatch::Native(_) => {
            // A nested call keeps the underlying identity, but starts a new operation.
            let handler = if lease.1.is_some() {
                DispatchAuthority::new(Lease(lease.0.clone(), None))
            } else {
                authority.clone()
            };
            invoke_native(&tools, metrics, (server, tool), args, &receipt, handler).await
        }
        Dispatch::Proxy => proxy(&tools, (server, tool), args, &receipt).await,
    }
}

/// Runs the Native handler of `server`/`tool` as the receipt's caller, under `authority`.
async fn invoke_native(
    tools: &NativeTools,
    metrics: Option<&Pool>,
    (server, tool): (&str, &str),
    args: Map<String, Value>,
    receipt: &Receipt,
    authority: DispatchAuthority,
) -> Result<Value, InProcessDispatchError> {
    let context = ToolContext {
        session_id: receipt.session_id.clone(),
        project_id: receipt.dispatch_project_id.clone(),
        principal: receipt.principal.clone(),
        caller: Some(receipt.caller.clone()),
        machine_id: tools.machine().map(str::to_owned),
        dispatch_authority: Some(authority),
        ..ToolContext::default()
    };
    let arguments = Value::Object(args);
    match intercept::invoke(tools.registry(), server, tool, context, arguments, metrics).await {
        Invoked::Dispatched(result) | Invoked::Panicked(result) => Ok(result),
        Invoked::Refused(refusal) => Err(InProcessDispatchError::ArgumentsRefused(refusal)),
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
    let request = proxy_request(
        (server, tool),
        args,
        receipt.session_id.clone(),
        receipt.project_id.clone(),
    );
    let reply = match &receipt.outbound {
        Outbound::Credential(credential) => {
            let mut inbound = Request::new(()).into_parts().0;
            inbound.extensions.insert(credential.clone());
            backend.client().call(&inbound, request).await
        }
        Outbound::DaemonOwned(owned) => {
            return daemon_owned_proxy(backend.client(), owned, request).await;
        }
        Outbound::NativeOnly => return Err(InProcessDispatchError::SeamUnavailable),
    };
    let mut reply = reply.map_err(compat_error)?;
    tool_result(std::mem::take(&mut reply.reply))
}

pub(crate) fn proxy_request(
    (server, tool): (&str, &str),
    args: Map<String, Value>,
    session_id: Option<String>,
    project_id: Option<String>,
) -> CallReq {
    CallReq {
        surface: "mcp".to_owned(),
        server_name: server.to_owned(),
        tool_name: tool.to_owned(),
        arguments: Value::Object(args),
        body: None,
        session_id,
        project_id,
        decided: None,
        prepared: None,
        timeout: None,
        cli_internal: false,
    }
}

pub(crate) async fn daemon_owned_proxy(
    client: &CompatClient,
    authority: &DaemonOwnedAuthority,
    request: CallReq,
) -> Result<Value, InProcessDispatchError> {
    let mut reply = client
        .call_daemon_owned(authority, request)
        .await
        .map_err(compat_error)?;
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
