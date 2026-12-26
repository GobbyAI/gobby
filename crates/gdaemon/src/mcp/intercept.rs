//! Interception: which `/mcp` requests the gateway serves natively, and how it serves them.
//!
//! A request is served natively only when every one of these holds; any other request is
//! relayed whole, so Python answers it exactly as it does without the gateway:
//! - the front door admitted it with an API key or a class A cookie;
//! - it is a POST whose `mcp-protocol-version` is absent or a handshake version;
//! - its `mcp-session-id` names an Open entry of the session table owned by this request's
//!   credential;
//! - its body is within the size limit and passes every SDK check, ending in one JSON-RPC
//!   request;
//! - that request is `tools/call` of the `call_tool`, `list_tools` or `get_tool_schema`
//!   meta-tool, or an explicitly Native `get_variable` or `set_variable` shortcut;
//! - neither its body nor a JSON-object string the wrapper parses writes an integer
//!   literal Python reads exactly and serde_json holds as a float (`-0`, or one beyond
//!   64 bits);
//! - the inner server:tool (for `list_tools`, the server) is compiled Native, or, for
//!   `call_tool` with a Proxy backend bound, any other backend, and the caller session the
//!   call names resolves;
//! - a `call_tool` of a Native tool does not carry the argument its definition is marked to
//!   relay with;
//! - the liveness probe of the session passes.
//!
//! One exception to the relay: while a closed tool's door is Native, a POST naming that
//! tool, held or not, that is not served natively is refused rather than relayed, and is
//! not relayed through the Proxy backend either ([`super::variable_doors`]).
//!
//! The checks up to the caller session are reads; the probe is the first upstream effect.
//! Discovery is then answered as [`super::discovery`] describes. A
//! served call then runs Python's `/mcp` `call_tool` in order: the wrapper's refusal, the
//! fence check, one policy pass under its deadline, the cancel admission (which, with no
//! namespace on `/mcp`, admits every call), the fence commit (a session that died
//! since the probe gets the SDK's 404 once), the dispatch under the client guard, the
//! post-dispatch hook for a call past Python's argument check, the schema lease latch, and
//! the answer in Python's shapes. From the dispatch to the latch a call runs in its own
//! task, so a request that goes away stops none of it.
//!
//! The listener's [`NativeRuntime`] holds the [`NativeTools`] the gateway dispatches to,
//! with the host policy and the session table, all built once at start.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Request, Response};
use futures_util::FutureExt;
use gobby_core::admission::Admission;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_results::envelope::ResultForm;
use serde_json::{Map, Value, json};

use super::argument_check;
use super::authority::{AuthorityClass, DispatchedPair, EffectAuthority};
use super::call_tool::{self, ClientGuard, WrapperRead};
use super::cancel::{CALL_ID_HEADER, Registry, Running, Scope};
use super::completion::{self, Finish};
use super::discovery;
use super::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use super::error_code;
use super::guards::{self, Era, HostPolicy, Verdict};
use super::in_process::{self, BoundDispatch};
use super::metrics::Recorder;
use super::preflight::Served;
use super::proxy_backend::{self, McpAnswer, McpLeg, ProxyCall};
use super::py_text;
use super::request_budget::{self, DispatchPhase, NativeCallMetrics};
use super::routing::{Backend, BackendTable, Dispatch};
use super::runtime::NativeRuntime;
use super::session::{
    EffectGuard, OwnerKey, ProbeOutcome, SESSION_HEADER, SessionTable, Ticket, session_not_found,
};
use super::surface::{Read, read_capped, resend, too_large};
use super::variable_doors;

/// The principal a Native handler is given for a caller Python reads as the operator.
const OPERATOR_PRINCIPAL: &str = "operator";

/// Resolves the caller session a `call_tool` names, under Python's caller-session rules.
pub trait CallerSessions: Send + Sync {
    /// The context of the caller session `reference` names for the request `inbound`: the
    /// session id and the session's project, or `project` when the call names one. `None`
    /// when either reference does not resolve or cannot be read, so the call relays.
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>>;
}

pub use super::native_tools::NativeTools;

/// What interception made of one `/mcp` request.
pub enum Interception {
    /// The gateway's own answer.
    Native(Response<Body>),
    /// The request, whole, for the relay.
    Relay(Request<Body>),
}

/// Serves `request` natively when it meets every interception condition under `runtime`,
/// or hands it back whole for the relay. Only a request that passes the header checks has
/// its body read, and a relayed body is sent on as it arrived.
pub async fn intercept(runtime: &NativeRuntime, request: Request<Body>) -> Interception {
    let (Some(tools), Some(table), Some(cancel)) =
        (runtime.tools(), runtime.sessions(), runtime.cancel())
    else {
        return Interception::Relay(request);
    };
    let session = request
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let held = OwnerKey::of(request.extensions()).is_some_and(|owner| {
        request.method() == Method::POST
            && guards::era(request.headers()) == Era::Handshake
            && session
                .as_deref()
                .is_some_and(|session| table.serves(session, &owner))
    });
    // While a closed tool's door is Native every POST is read, held or not, so a call naming
    // that tool is served natively or refused, never relayed.
    let closed = variable_doors::closed_tools(tools.table());
    if !held && (closed.is_empty() || request.method() != Method::POST) {
        return Interception::Relay(request);
    }
    let (parts, body) = request.into_parts();
    let (bytes, trailers) = match read_capped(body).await {
        Read::Whole { bytes, trailers } => (bytes, trailers),
        Read::TooLarge => return Interception::Native(too_large()),
        Read::Broken(body) => return Interception::Relay(Request::from_parts(parts, body)),
    };
    // A body that is not UTF-8 names no tool to Python, which answers its parse error; while
    // a closed door is Native that answer is given here, before any gate.
    if !closed.is_empty()
        && let Some(response) = variable_doors::not_utf8(&bytes, session.as_deref())
    {
        return Interception::Native(response);
    }
    let served = match session.as_deref().filter(|_| held) {
        Some(session) => {
            let call = Call {
                cancel,
                policy: runtime.host_policy(),
                metrics_pool: runtime.metrics_pool.as_ref(),
                tools,
                table,
                parts: &parts,
                session,
            };
            call.serve(&bytes).await
        }
        None => None,
    };
    if let Some(response) = served {
        return Interception::Native(response);
    }
    match variable_doors::closed_call(&closed, &bytes) {
        Some((tool, id)) => {
            Interception::Native(variable_doors::refusal(&id, session.as_deref(), tool))
        }
        None => Interception::Relay(Request::from_parts(parts, resend(bytes, trailers))),
    }
}

/// One `/mcp` request whose header checks passed.
pub(super) struct Call<'a> {
    cancel: &'a Arc<Registry>,
    pub(super) policy: Option<&'a HostPolicy>,
    metrics_pool: Option<&'a Arc<Pool>>,
    pub(super) tools: &'a Arc<NativeTools>,
    pub(super) table: &'a Arc<SessionTable>,
    pub(super) parts: &'a Parts,
    pub(super) session: &'a str,
}

impl Call<'_> {
    /// The native answer to the request with `body`, or `None` when it relays.
    async fn serve(&self, body: &[u8]) -> Option<Response<Body>> {
        if guards::legacy(self.policy, &self.parts.method, &self.parts.headers, body)
            != Verdict::Pass
        {
            return None;
        }
        let message: Value = serde_json::from_slice(body).ok()?;
        if message.get("method").and_then(Value::as_str) != Some("tools/call")
            || py_text::writes_an_integer_held_as_float(body)
        {
            return None;
        }
        let id = message.get("id")?.clone();
        let params = message.get("params")?.as_object()?;
        let parameters = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(parameters)) => parameters.clone(),
            Some(_) => return None,
        };
        let name = params.get("name").and_then(Value::as_str)?;
        if let Some(compare) = &self.tools.compare
            && let Some(response) = compare.discovery(self, &id, name, &parameters).await
        {
            return Some(response);
        }
        match name {
            "call_tool" => {
                self.call_tool(&id, call_tool::read_wrapper(&parameters)?, false)
                    .await
            }
            "get_variable" | "set_variable" => {
                let read = WrapperRead {
                    server: "gobby".into(),
                    tool: name.into(),
                    session_id: Some(parameters.get("session_id")?.as_str()?.to_owned()),
                    arguments: Ok(parameters),
                    project_id: None,
                    intent: None,
                };
                self.call_tool(&id, read, true).await
            }
            "list_tools" => discovery::list_tools(self, &id, &parameters).await,
            "get_tool_schema" => discovery::get_tool_schema(self, &id, &parameters).await,
            _ => None,
        }
    }

    /// Serves a wrapper call or a native shortcut through the same policy and dispatch.
    async fn call_tool(
        &self,
        id: &Value,
        mut read: WrapperRead,
        direct: bool,
    ) -> Option<Response<Body>> {
        // The caller's name stays on the call the caller made, Python's completion input.
        let raw = read.server.clone();
        let selected =
            super::resolve::select(self.tools.table(), &mut read.server, &read.tool, !direct);
        // A Native entry passes its own policy; any other passes the Proxy backend's
        // resolving policy, and relays whole when no Proxy backend is bound.
        let native = matches!(selected, Dispatch::Native(_));
        let pool = self.metrics_pool.filter(|_| native);
        let policy = match selected {
            Dispatch::Native(policy) => {
                let registered = self.tools.registry().tool(&read.server, &read.tool);
                if let (Some(tool), Ok(arguments)) = (registered, &read.arguments)
                    && tool.relays(arguments)
                {
                    return None;
                }
                policy
            }
            // A closed tool is never relayed, through the Proxy backend either.
            Dispatch::Proxy
                if !direct
                    && !variable_doors::closed_tools(self.tools.table())
                        .iter()
                        .any(|closed| *closed == read.tool) =>
            {
                Arc::clone(self.tools.proxy()?.policy())
            }
            Dispatch::Proxy => return None,
        };
        let reference = read.session_id.as_deref()?;
        let context = self
            .tools
            .sessions()
            .resolve(self.parts, reference, read.project_id.as_deref())
            .await?;
        let ProbeOutcome::Proceed(ticket) = self.table.probe(self.parts, self.session).await else {
            return None;
        };
        let answer = |(content, is_error): (Vec<Value>, bool)| {
            Some(sse(
                id,
                self.session,
                json!({"content": content, "isError": is_error}),
            ))
        };
        let failure = |error: String| answer(call_tool::shape(call_tool::failure(error), None));
        let arguments = match read.arguments {
            Ok(arguments) => arguments,
            Err(refusal) => return failure(refusal),
        };
        let guard = ClientGuard::prepare(&read.tool, arguments);
        let mut call = CanonicalCall {
            server: read.server,
            tool: read.tool,
            arguments: guard.arguments.clone(),
        };
        self.table.check(&ticket).ok()?;
        let (server, tool) = (call.server.clone(), call.tool.clone());
        let caller = CanonicalCall {
            server: raw,
            ..call.clone()
        };
        if native {
            context.preserve_failure_identity(&call);
        }
        super::session_argument::rewrite(pool, &*policy, &context, &mut call.arguments).await;
        let proxy = self.tools.proxy().filter(|_| !direct);
        let routed = policy_route(
            self.tools.table(),
            &*policy,
            &context,
            call,
            proxy.is_some(),
        );
        let (call, target) = match routed.await {
            Ok(decided) => decided,
            Err(payload) => {
                // An invalid-call answer's lease derives from the policy's reply, so it is
                // written only while that decision's generation stands and the session lives.
                if let Some(leases) = self.tools.leases()
                    && latches_schema_lease(&payload)
                {
                    match self.table.fence(&ticket).await {
                        Ok(_effect) if admits_effect(&*policy, &context) => {
                            leases.record(&context.session_id, &server, &tool).await;
                        }
                        _ => leases.skip(&server, &tool),
                    }
                }
                if direct {
                    return answer((
                        vec![json!({"text": payload.to_string(), "type": "text"})],
                        true,
                    ));
                }
                return answer(call_tool::shape(payload, None));
            }
        };
        if let Some(refusal) = &guard.refusal {
            return failure(refusal.clone());
        }
        // The cancel step: no class admitted on `/mcp` carries a namespace, so this admits
        // every call unregistered, ahead of the fence as on every other call entry.
        let call_id = self
            .parts
            .headers
            .get(CALL_ID_HEADER)
            .and_then(|value| value.to_str().ok());
        let scope = Scope::of(self.parts.extensions.get::<Admission>());
        let running = match self.cancel.admit(scope.as_ref(), call_id) {
            Ok(running) => running,
            Err(refused) => {
                return answer(call_tool::shape(
                    refused.payload(&call.server, &call.tool),
                    None,
                ));
            }
        };
        let Ok(effect) = self.table.fence(&ticket).await else {
            return Some(session_not_found());
        };
        let bound = if matches!(&target, Target::Native) {
            let Ok(bound) =
                in_process::bind_native_dispatch(self.parts, &context, &call, Some(&*policy)).await
            else {
                return failure("policy evaluation unavailable".into());
            };
            bound
        } else {
            None
        };
        if !admits_effect(&*policy, &context) {
            return failure("policy evaluation unavailable".into());
        }
        let (tools, table) = (Arc::clone(self.tools), Arc::clone(self.table));
        let (inbound, proxy) = (self.parts.clone(), proxy.cloned());
        let metrics_pool = self.metrics_pool.cloned();
        let session_ref = reference.to_owned();
        let (server, tool) = (call.server.clone(), call.tool.clone());
        let capped = guard.capped;
        let work = async move {
            let (result, handler_reply) = match (target, proxy) {
                (Target::Proxy, Some(proxy)) => {
                    let leg = McpLeg {
                        proxy: ProxyCall {
                            inbound: &inbound,
                            context: &context,
                            call: &call,
                            session_ref: &session_ref,
                            project_ref: read.project_id.as_deref(),
                            timeout: guard.timeout,
                            surface: proxy_backend::Surface::Mcp,
                        },
                        caller: &caller,
                        intent: read.intent.as_deref(),
                        limit: guard.limit(),
                    };
                    let compared =
                        tools.table().backend(&call.server, &call.tool) == Backend::Compare;
                    let effect = (effect, running);
                    let answered = match tools.compare.as_ref().filter(|_| compared) {
                        Some(compare) => compare.mcp(&tools, &proxy, leg, effect).await,
                        None => {
                            let hook = &**tools.post_dispatch();
                            proxy_backend::dispatch_mcp(&proxy, hook, leg, effect).await
                        }
                    };
                    match answered {
                        Some(McpAnswer::Shaped(result)) => (result, false),
                        Some(tool_result) => return tool_result,
                        None => {
                            let timeout = guard.timeout.unwrap_or_default();
                            (call_tool::wrapper_timeout(&guard.tool, timeout), false)
                        }
                    }
                }
                _ => {
                    let pair = handler_pair(&context);
                    let finish = Finish {
                        served: Served::Mcp,
                        context: &context,
                        caller: &caller,
                        fin: &call,
                        dispatched_pair: DispatchedPair {
                            session_id: pair.0.as_deref(),
                            project_id: pair.1.as_deref(),
                        },
                        enforce: true,
                        offload: true,
                        cli_internal: false,
                        intent: read.intent.as_deref(),
                        form: ResultForm::Plain,
                    };
                    let hook = &**tools.post_dispatch();
                    let armed = match hook.arm_native(&finish).await {
                        Ok(armed) => armed,
                        Err(refusal) => return McpAnswer::Shaped(refusal),
                    };
                    let tool_context = ToolContext {
                        session_id: pair.0.clone(),
                        project_id: pair.1.clone(),
                        caller_machine: context
                            .effect_authority
                            .as_ref()
                            .and_then(EffectAuthority::verified_machine),
                        principal: handler_principal(&context),
                        caller: handler_caller(&context),
                        machine_id: tools.machine().map(str::to_owned),
                        intent: read.intent.clone(),
                        dispatch_authority: bound.as_ref().map(|bound| bound.authority().clone()),
                        ..ToolContext::default()
                    };
                    let dispatched = dispatch(
                        &tools,
                        tool_context,
                        &call,
                        &guard,
                        (effect, running, bound),
                        metrics_pool.as_ref(),
                        direct,
                    );
                    let (invoked, handler_reply) = dispatched.await;
                    let result = match invoked {
                        Invoked::Dispatched(result) => {
                            completion::finish_native(hook, finish, result, armed).await
                        }
                        Invoked::Refused(refusal) => refusal,
                    };
                    (result, handler_reply)
                }
            };
            latch_schema_lease(&tools, &table, &ticket, &context, &call, &result).await;
            // A returned tool payload uses the shortcut envelope even if it reports failure.
            if direct
                && handler_reply
                && result.get("error_code").and_then(Value::as_str)
                    != Some(completion::DISPATCH_SCOPE_MISMATCH)
            {
                let text = serde_json::to_string_pretty(&result).unwrap_or_default();
                return McpAnswer::ToolResult(json!({
                    "content": [{"text": text, "type": "text"}],
                    "isError": false,
                    "structuredContent": result,
                }));
            }
            McpAnswer::Shaped(result)
        };
        match detached(&server, &tool, work)
            .await
            .unwrap_or_else(McpAnswer::Shaped)
        {
            McpAnswer::Shaped(result) => answer(call_tool::shape(result, capped)),
            McpAnswer::ToolResult(result) => Some(sse(id, self.session, result)),
        }
    }
}

/// Whether the decision `policy` stamped on `context` still authorizes an effect. A context
/// no stamping policy decided is admitted.
pub(super) fn admits_effect(policy: &dyn PreDispatch, context: &CallContext) -> bool {
    context
        .policy_stamp
        .get()
        .is_none_or(|stamp| policy.admits_effect(stamp))
}

/// The backend a decided call is dispatched by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// In process, through the composed registry.
    Native,
    /// Through the compatibility endpoint.
    Proxy,
}

/// One pass of `policy` over `call` in `context`, under its deadline: the call to dispatch,
/// or the payload that answers instead. A Rewrite whose target is not Native fails closed.
pub(super) async fn policy_pass(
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
pub(super) async fn policy_route(
    table: &BackendTable,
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
        use crate::front_door::hook_runtime::pre_dispatch_failure::FailureKind;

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
    let native =
        |server: &str, tool: &str| matches!(table.dispatch(server, tool), Dispatch::Native(_));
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
            let call = CanonicalCall {
                server,
                tool,
                arguments,
            };
            Ok((call, target))
        }
        Ok(Ok(PolicyOutcome::NativeRewrite { .. })) | Ok(Err(PolicyError::Refused)) => {
            Err(call_tool::failure("policy evaluation refused"))
        }
        Ok(Err(PolicyError::Unavailable)) | Err(_) => {
            Err(call_tool::failure("policy evaluation unavailable"))
        }
    }
}

/// What [`invoke`] made of one call.
pub(super) enum Invoked {
    /// The call reached the dispatch, and this is what it answered, success or not. The
    /// post-dispatch hook runs for it.
    Dispatched(Value),
    /// Python's own argument check refused the call before the dispatch, so no metrics are
    /// recorded and no post-dispatch hook runs (tool_execution.py:520-543, 570-626).
    Refused(Value),
}

/// Records the schema lease `result` unlocks for the caller session, while the MCP session
/// `ticket` names still lives.
async fn latch_schema_lease(
    tools: &NativeTools,
    table: &SessionTable,
    ticket: &Ticket,
    context: &CallContext,
    call: &CanonicalCall,
    result: &Value,
) {
    if let Some(leases) = tools.leases()
        && latches_schema_lease(result)
    {
        match table.fence(ticket).await {
            Ok(_effect) => {
                leases
                    .record(&context.session_id, &call.server, &call.tool)
                    .await
            }
            Err(_) => leases.skip(&call.server, &call.tool),
        }
    }
}

/// Runs `work`, an admitted call of `server`:`tool` and the steps after its dispatch, in its
/// own task, so a request that goes away stops none of it. The call's writes keep the write
/// fence binding its request entered with. A task that ends without a result is the failure
/// that answers the call.
pub(super) async fn detached<T: Send + 'static>(
    server: &str,
    tool: &str,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, Value> {
    let running = tokio::spawn(gobby_core::postgres_pool::FenceCapture::carry(work));
    running
        .await
        .map_err(|error| no_result(server, tool, &error))
}

/// The failure of a call whose task ended without a result.
fn no_result(server: &str, tool: &str, error: &tokio::task::JoinError) -> Value {
    let error_class = if error.is_panic() {
        "panic"
    } else {
        "cancelled"
    };
    tracing::warn!(server, tool, error_class, "call ended without a result");
    failed(
        server,
        tool,
        "EXECUTION_ERROR",
        "Tool call ended without a result".to_owned(),
    )
}

/// Whether `result` latches the tool's schema lease for the caller session: an
/// `INVALID_ARGUMENTS` result carrying an object schema, whatever answered it
/// (tool_execution.py:222-234).
pub(super) fn latches_schema_lease(result: &Value) -> bool {
    result.get("error_code").and_then(Value::as_str) == Some("INVALID_ARGUMENTS")
        && result.get("schema").is_some_and(Value::is_object)
}

/// The session and project a Native handler is given: the authorized scope's session and
/// dispatch project when the policy authorized one, else the caller context's pair.
pub(super) fn handler_pair(context: &CallContext) -> (Option<String>, Option<String>) {
    match context.authorized_scope.get() {
        Some(scope) => (
            scope.session_id().map(str::to_owned),
            scope.dispatch_project_id().map(str::to_owned),
        ),
        None => (Some(context.session_id.clone()), context.project_id.clone()),
    }
}

/// The authority a Native handler runs under, on `/mcp`, REST and in process alike: the
/// authorized scope's when the policy authorized one, else the caller context's; none when
/// the call carries no authority.
fn handler_authority(context: &CallContext) -> Option<&EffectAuthority> {
    match context.authorized_scope.get() {
        Some(scope) => Some(scope.authority()),
        None => context.effect_authority.as_ref(),
    }
}

/// The principal a Native handler is given, from its [`handler_authority`] (see
/// [`authority_principal`]).
pub(super) fn handler_principal(context: &CallContext) -> Option<String> {
    authority_principal(handler_authority(context)?)
}

/// The verified caller a Native handler is given, from its [`handler_authority`].
pub(super) fn handler_caller(context: &CallContext) -> Option<ToolCaller> {
    handler_authority(context).map(EffectAuthority::tool_caller)
}

/// The principal a Native handler running under `authority` is given: the operator for an
/// API key or a class A browser session, the two callers Python's request principal reads
/// as the operator (`servers/auth_service.py:578-595`); none for any other authority.
pub(super) fn authority_principal(authority: &EffectAuthority) -> Option<String> {
    match authority.class() {
        AuthorityClass::ApiKey | AuthorityClass::Browser => Some(OPERATOR_PRINCIPAL.to_owned()),
        AuthorityClass::Agent | AuthorityClass::DaemonOwned => None,
    }
}

/// Dispatches `call` with the handler's `tool_context`, holding the session `effect`, the
/// cancel registration and the invocation's dispatch receipt while the tool runs. A guarded
/// call is awaited for its timeout plus the wrapper's grace, after which the wrapper's timeout
/// payload answers and the call keeps running, still holding all three; any other call is
/// awaited in place.
async fn dispatch(
    tools: &Arc<NativeTools>,
    tool_context: ToolContext,
    call: &CanonicalCall,
    guard: &ClientGuard,
    effect: (EffectGuard, Running, Option<BoundDispatch>),
    metrics_pool: Option<&Arc<Pool>>,
    direct: bool,
) -> (Invoked, bool) {
    let arguments = Value::Object(call.arguments.clone());
    let (Some(limit), Some(timeout)) = (guard.limit(), guard.timeout) else {
        let _effect = effect;
        return invoke_with_result_shape(
            tools.registry(),
            &call.server,
            &call.tool,
            tool_context,
            arguments,
            metrics_pool.map(Arc::as_ref).into(),
            direct,
        )
        .await;
    };
    let running = {
        let tools = Arc::clone(tools);
        let (server, tool) = (call.server.clone(), call.tool.clone());
        let metrics_pool = metrics_pool.cloned();
        // The call's writes keep the write fence binding its request entered with.
        tokio::spawn(gobby_core::postgres_pool::FenceCapture::carry(async move {
            let _effect = effect;
            invoke_with_result_shape(
                tools.registry(),
                &server,
                &tool,
                tool_context,
                arguments,
                metrics_pool.as_deref().into(),
                direct,
            )
            .await
        }))
    };
    let failure = match tokio::time::timeout(limit, running).await {
        Ok(Ok(result)) => return result,
        Ok(Err(error)) => no_result(&call.server, &call.tool, &error),
        Err(_) => call_tool::wrapper_timeout(&guard.tool, timeout),
    };
    (Invoked::Dispatched(failure), false)
}

/// The tool's result, or Python's except-path payload for its error. Python checks the
/// arguments with its own checker before the dispatch whose finally block records metrics,
/// and answers a refusal from there (tool_execution.py:499-545, 691-723), so that refusal
/// records nothing. A call past that check is dispatched, and every outcome from there on
/// is recorded: the registry's schema check, which runs inside the call ahead of the
/// handler and stands where Python's tool would refuse a bound only the schema states, and
/// a handler's own refusal alike.
pub(super) async fn invoke(
    registry: &ToolRegistry,
    server: &str,
    tool: &str,
    context: ToolContext,
    arguments: Value,
    metrics_pool: Option<&Pool>,
) -> Invoked {
    invoke_with_result_shape(
        registry,
        server,
        tool,
        context,
        arguments,
        metrics_pool.into(),
        false,
    )
    .await
    .0
}

pub(super) async fn invoke_with_result_shape(
    registry: &ToolRegistry,
    server: &str,
    tool: &str,
    context: ToolContext,
    mut arguments: Value,
    metrics: NativeCallMetrics<'_>,
    direct: bool,
) -> (Invoked, bool) {
    if let (Some(registered), Value::Object(map)) = (registry.tool(server, tool), &mut arguments) {
        let schema = registered.input_schema();
        argument_check::inject(
            map,
            schema,
            context.session_id.as_deref(),
            context.project_id.as_deref(),
        );
        let errors = argument_check::check(map, schema);
        if !errors.is_empty() {
            let refusal = argument_check::refusal(server, tool, errors, schema);
            return (Invoked::Refused(refusal), false);
        }
    }
    let (result, handler_reply) =
        dispatched(registry, server, tool, context, arguments, metrics, direct).await;
    (Invoked::Dispatched(result), handler_reply)
}

/// The result of the dispatch of a call past Python's check, recorded in `metrics_pool`.
async fn dispatched(
    registry: &ToolRegistry,
    server: &str,
    tool: &str,
    context: ToolContext,
    arguments: Value,
    metrics: NativeCallMetrics<'_>,
    direct: bool,
) -> (Value, bool) {
    let recorder = metrics.pool.and_then(|pool| Recorder::new(pool, &context));
    let started = Instant::now();
    let call = AssertUnwindSafe(registry.call(server, tool, context, arguments)).catch_unwind();
    let result = request_budget::observe(metrics.budget, DispatchPhase::NativeHandler, call).await;
    let handler_reply = result.as_ref().is_ok_and(Result::is_ok);
    if let Some(recorder) = recorder {
        recorder
            .record(server, tool, handler_reply, started.elapsed())
            .await;
    }
    let result = match result {
        Ok(result) => result,
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .filter(|message| !message.is_empty())
                .unwrap_or("RuntimeError");
            tracing::warn!(server, tool, "native MCP tool panicked");
            // Python's except path classifies the raised message and gives an argument
            // error the schema guidance (tool_execution.py:743-783).
            let failure = if error_code::is_argument_error(message) {
                invalid_arguments(registry, server, tool, message.to_owned())
            } else {
                failed(
                    server,
                    tool,
                    error_code::classify(message),
                    message.to_owned(),
                )
            };
            return (failure, false);
        }
    };
    let result = match result {
        Ok(mut result) => {
            // Python normalizes wrapper results before after-workflow and offload.
            if !direct
                && let Some(object) = result.as_object_mut()
                && object.get("success") == Some(&Value::Bool(true))
            {
                object.shift_remove("success");
            }
            result
        }
        Err(ToolError::InvalidArguments(message)) => {
            invalid_arguments(registry, server, tool, message)
        }
        Err(error @ ToolError::UnknownTool { .. }) => {
            failed(server, tool, "TOOL_NOT_FOUND", error.to_string())
        }
        Err(ToolError::Failed { code, message }) => failed(server, tool, &code, message),
    };
    (result, handler_reply)
}

/// Python's schema guidance for an argument error (schema_guidance.py:68-96), with the
/// tool's input schema when the registry holds the tool.
fn invalid_arguments(registry: &ToolRegistry, server: &str, tool: &str, message: String) -> Value {
    let schema = registry
        .tool(server, tool)
        .map(|registered| registered.input_schema().clone());
    let mut payload = json!({
        "success": false,
        "error": message,
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": [message],
        "server_name": server,
        "tool_name": tool,
        "hint": "Review the schema for the accepted arguments.",
    });
    if let (Some(schema), Value::Object(map)) = (schema, &mut payload) {
        map.insert("schema".into(), schema);
    }
    if let Value::Object(map) = &mut payload {
        map.insert("fallback_suggestions".into(), json!([]));
    }
    payload
}

/// Python's except-path payload for a tool call that raised.
fn failed(server: &str, tool: &str, code: &str, error: String) -> Value {
    json!({
        "success": false,
        "error": error,
        "error_code": code,
        "server_name": server,
        "tool_name": tool,
        "fallback_suggestions": [],
    })
}

/// The SDK's answer to `tools/call` request `id` in `session`: one server-sent event
/// carrying the call's `result`.
pub(super) fn sse(id: &Value, session: &str, result: Value) -> Response<Body> {
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    let mut response = Response::new(Body::from(format!(
        "event: message\r\ndata: {message}\r\n\r\n"
    )));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Ok(session) = HeaderValue::from_str(session) {
        headers.insert(SESSION_HEADER, session);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call with no authorized scope and no authority is never the operator.
    #[test]
    fn a_context_with_no_scope_and_no_authority_has_no_principal() {
        let context = CallContext::new("fixture-session", Some("fixture-project".into()));
        assert!(context.authorized_scope.get().is_none());
        assert!(context.effect_authority.is_none());
        assert_eq!(handler_principal(&context), None);
    }
}
