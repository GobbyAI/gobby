//! The Proxy backend: a call whose decided target is not Native is dispatched by Python's
//! loopback compatibility endpoint, after the gateway's own policy pass.
//!
//! The pass that decided the call is the resolving one, so its allow carries the ticket the
//! endpoint redeems for exactly the decided tuple and pair. A decision with no ticket sends
//! nothing: it answers the op's unresolved payload when it carried one, and otherwise that
//! policy evaluation was refused. The call goes to the endpoint once, with the caller's own
//! session and project references, the decided pair and the ticket. A dispatched reply must
//! name the decided target and carry every decided argument unchanged, apart from the keys
//! Python fills in; any other reply is an endpoint fault and answers "dispatch identity
//! mismatch". The pair the endpoint dispatched in is handed to completion, which checks it
//! against the authorized scope.
//!
//! A REST call that no policy pass decided has no decided target. Python resolves its server,
//! tool and arguments itself, and the reply names the call as it ran.

use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::tool_results::envelope::ResultForm;
use serde_json::{Map, Value, json};

use super::authority::{AuthorizedScope, DispatchedPair};
use super::call_tool::{failure, truthy};
use super::compat_client::{
    CallReply, CallReq, CompatClient, CompatError, DecidedPair, PreparedTicket, REQUEST_MAX_BYTES,
};
use super::completion::{self, Finish};
use super::dispatch::{CallContext, CanonicalCall, PostDispatch, PreDispatch};
use super::preflight::Served;
use super::rest_shapes;

/// The argument keys the endpoint may add to any decided call: its schema injection.
const INJECTED: [&str; 2] = ["session_id", "project_id"];

/// The argument Python fills in with the effective session, on the two agent spawn tools only.
const PARENT_SESSION: &str = "parent_session_id";

/// The Proxy backend: the resolving policy its calls pass, and the endpoint client.
pub struct ProxyBackend {
    policy: Arc<dyn PreDispatch>,
    client: Arc<CompatClient>,
}

/// One call the backend sends.
pub struct ProxyCall<'a> {
    /// The inbound request whose credential the endpoint sees.
    pub inbound: &'a Parts,
    /// The call's context, carrying the policy's stamp and authorized scope.
    pub context: &'a CallContext,
    /// The call as the policy decided it.
    pub call: &'a CanonicalCall,
    /// The caller session reference the call named.
    pub session_ref: &'a str,
    /// The project the call named.
    pub project_ref: Option<&'a str>,
    /// The tool timeout the client guard applies, in seconds.
    pub timeout: Option<f64>,
    /// The surface the call arrived on.
    pub surface: Surface<'a>,
}

impl ProxyCall<'_> {
    /// Whether the call arrived on a REST route and no policy pass decided it.
    pub(super) fn undecided(&self) -> bool {
        matches!(self.surface, Surface::Rest { .. })
            && self.context.policy_stamp.get().is_none()
            && self.context.native_rewrite_stamp().is_none()
    }
}

/// The surface a Proxy call arrived on.
#[derive(Debug, Clone, Copy)]
pub enum Surface<'a> {
    /// `/mcp`: the call carries the caller's own session and project references.
    Mcp,
    /// A REST route: the call carries the route's body, and is sent undecided when no
    /// policy pass ran.
    Rest { body: &'a Value, cli_internal: bool },
}

/// What the backend made of one call.
#[derive(Debug)]
pub enum Proxied {
    /// The endpoint dispatched the call.
    Dispatched(Box<Dispatched>),
    /// Nothing was dispatched, or the reply is not usable; this answers the call.
    Answered(Value),
}

/// A call the endpoint dispatched: the call as it ran, with the arguments the endpoint
/// injected, its result, and the pair it dispatched in.
#[derive(Debug)]
pub struct Dispatched {
    pub fin: CanonicalCall,
    pub result: Value,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    /// Whether the result is an MCP tool result, answered as it stands.
    pub tool_result: bool,
    /// The reply, held while its large-reply permit is needed.
    pub reply: CallReply,
}

impl ProxyBackend {
    /// A backend whose calls pass `policy` and are sent through `client`.
    pub fn new(policy: Arc<dyn PreDispatch>, client: CompatClient) -> Self {
        Self {
            policy,
            client: Arc::new(client),
        }
    }

    /// The resolving policy every call the backend serves passes.
    pub fn policy(&self) -> &Arc<dyn PreDispatch> {
        &self.policy
    }

    /// The endpoint client the backend sends through.
    pub fn client(&self) -> &CompatClient {
        &self.client
    }

    pub(crate) fn shared_client(&self) -> Arc<CompatClient> {
        Arc::clone(&self.client)
    }

    /// Sends `call` to the endpoint once, when its decision carries a ticket, or undecided
    /// when it arrived on a REST route and no policy pass ran.
    pub async fn call(&self, call: ProxyCall<'_>) -> Result<Proxied, CompatError> {
        match request(&call) {
            Ok(request) => self.send(call, request).await,
            Err(answer) => Ok(Proxied::Answered(answer)),
        }
    }

    /// Sends `request`, built for `call`, to the endpoint once.
    async fn send(&self, call: ProxyCall<'_>, request: CallReq) -> Result<Proxied, CompatError> {
        let mut reply = super::request_budget::observe(
            call.context.request_budget.as_deref(),
            super::request_budget::DispatchPhase::ProxyResponse,
            self.client.call(call.inbound, request),
        )
        .await?;
        let body = std::mem::take(&mut reply.reply);
        read_reply(&call, body, reply)
    }
}

/// The endpoint request for `call`, or what answers it when its decision carries no ticket.
fn request(call: &ProxyCall<'_>) -> Result<CallReq, Value> {
    let stamp = call.context.policy_stamp.get();
    let (surface, body, cli_internal, session_id, project_id) = match call.surface {
        Surface::Mcp => (
            "mcp",
            None,
            false,
            Some(call.session_ref.to_owned()),
            call.project_ref.map(str::to_owned),
        ),
        Surface::Rest { body, cli_internal } => {
            ("rest", Some(body.clone()), cli_internal, None, None)
        }
    };
    let (decided, prepared) = if call.undecided() {
        (None, None)
    } else {
        let (Some(ticket), Some(scope)) = (
            stamp.and_then(|stamp| stamp.ticket.clone()),
            call.context.authorized_scope.get(),
        ) else {
            let unresolved = stamp.and_then(|stamp| stamp.unresolved.clone());
            return Err(unresolved.unwrap_or_else(|| failure("policy evaluation refused")));
        };
        let decided = DecidedPair {
            session_id: scope.session_id().map(str::to_owned),
            project_id: scope.project_id().map(str::to_owned),
        };
        (Some(decided), Some(PreparedTicket { ticket }))
    };
    Ok(CallReq {
        surface: surface.to_owned(),
        server_name: call.call.server.clone(),
        tool_name: call.call.tool.clone(),
        arguments: Value::Object(call.call.arguments.clone()),
        body,
        session_id,
        project_id,
        decided,
        prepared,
        timeout: call.timeout,
        cli_internal,
    })
}

/// What the endpoint's reply `body` to `sent` answers. An MCP tool result keeps its null
/// fields on REST, where Python's route serializes the model with them, and loses them on
/// `/mcp`.
fn read_reply(sent: &ProxyCall<'_>, body: Value, held: CallReply) -> Result<Proxied, CompatError> {
    let call = sent.call;
    let Value::Object(mut body) = body else {
        return Err(CompatError::Decode);
    };
    if let Some(refusal) = body.get("refusal").and_then(Value::as_str) {
        return Ok(Proxied::Answered(failure(refusal)));
    }
    let dispatched = body
        .get("dispatched")
        .and_then(Value::as_bool)
        .ok_or(CompatError::Decode)?;
    if body.get("result_type").and_then(Value::as_str) == Some("too_large") {
        return Ok(Proxied::Answered(json!({
            "success": false,
            "error": "the call ran; its result exceeded the reply bound",
            "error_code": "RESULT_TOO_LARGE",
            "server_name": call.server,
            "tool_name": call.tool,
        })));
    }
    let tool_result = body.get("result_type").and_then(Value::as_str) == Some("call_tool_result");
    let mut result = body.remove("result").ok_or(CompatError::Decode)?;
    if tool_result
        && matches!(sent.surface, Surface::Mcp)
        && let Value::Object(map) = &mut result
    {
        map.retain(|_, value| !value.is_null());
    }
    if !dispatched {
        return Ok(Proxied::Answered(result));
    }
    if !sent.undecided() && !identity_holds(call, &body) {
        tracing::warn!(
            server = %call.server,
            tool = %call.tool,
            "dispatch identity mismatch: the endpoint dispatched another call than the decided one"
        );
        return Ok(Proxied::Answered(json!({
            "success": false,
            "error": "the call ran; dispatch identity mismatch",
            "error_code": "DISPATCH_IDENTITY_MISMATCH",
            "server_name": call.server,
            "tool_name": call.tool,
        })));
    }
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
    let (session_id, project_id) = (text("effective_session_id"), text("project_id"));
    // The call as it ran. A decided one passed the identity check; an undecided one is known
    // only from here.
    let (Some(server), Some(tool)) = (text("server_name"), text("tool_name")) else {
        return Err(CompatError::Decode);
    };
    let Some(Value::Object(arguments)) = body.remove("arguments") else {
        return Err(CompatError::Decode);
    };
    Ok(Proxied::Dispatched(Box::new(Dispatched {
        fin: CanonicalCall {
            server,
            tool,
            arguments,
        },
        result,
        session_id,
        project_id,
        tool_result,
        reply: held,
    })))
}

/// Whether the reply names `call`'s server and tool and carries every decided argument
/// unchanged, apart from the keys the endpoint injects and the parent session Python fills in.
fn identity_holds(call: &CanonicalCall, body: &Map<String, Value>) -> bool {
    let Some(arguments) = body.get("arguments").and_then(Value::as_object) else {
        return false;
    };
    let filled = parent_session_filled(call, arguments, body.get("effective_session_id"));
    body.get("server_name").and_then(Value::as_str) == Some(call.server.as_str())
        && body.get("tool_name").and_then(Value::as_str) == Some(call.tool.as_str())
        && call.arguments.iter().all(|(key, value)| {
            arguments.get(key) == Some(value) || (filled && key == PARENT_SESSION)
        })
        && arguments.keys().all(|key| {
            call.arguments.contains_key(key)
                || INJECTED.contains(&key.as_str())
                || (filled && key == PARENT_SESSION)
        })
}

/// Whether `arguments` differ from `call`'s by the parent session Python fills in: an agent
/// spawn whose decided parent is absent or falsy runs under the effective session
/// (`_inject_agent_parent_session_argument` in `tool_execution.py`).
fn parent_session_filled(
    call: &CanonicalCall,
    arguments: &Map<String, Value>,
    effective_session: Option<&Value>,
) -> bool {
    call.server == "gobby-agents"
        && matches!(call.tool.as_str(), "spawn_agent" | "evaluate_spawn")
        && !truthy(call.arguments.get(PARENT_SESSION))
        && effective_session
            .and_then(Value::as_str)
            .is_some_and(|session| !session.is_empty())
        && arguments.get(PARENT_SESSION) == effective_session
}

/// The answer to a call whose endpoint exchange failed with `error`. Nothing is retried.
pub fn error_answer(call: &CanonicalCall, error: &CompatError) -> Value {
    let (message, code) = match error {
        CompatError::Unavailable | CompatError::NoOutboundForm => {
            ("the MCP backend is unavailable", "BACKEND_UNAVAILABLE")
        }
        // The admission gate's refusal comes before any route, so the call never ran.
        CompatError::Status(status, _) if *status < 500 || error.is_shutdown_refusal() => (
            "the compatibility endpoint refused the call",
            "COMPAT_REFUSED",
        ),
        // The endpoint can fail unexpectedly after it dispatched.
        CompatError::Status(..)
        | CompatError::Timeout
        | CompatError::DispatchUnknown
        | CompatError::TooLarge
        | CompatError::Decode => (
            "the call may have run; its reply was lost",
            "DISPATCH_UNKNOWN",
        ),
    };
    let mut answer = json!({
        "success": false,
        "error": message,
        "error_code": code,
        "server_name": call.server,
        "tool_name": call.tool,
    });
    if let CompatError::Status(status, refusal) = error {
        answer["status"] = json!(status);
        answer["refusal"] = refusal.clone();
    }
    answer
}

/// One Proxy dispatch on `/mcp`.
pub(super) struct McpLeg<'a> {
    pub(super) proxy: ProxyCall<'a>,
    pub(super) caller: &'a CanonicalCall,
    pub(super) intent: Option<&'a str>,
    /// How long the wrapper waits for the endpoint, when the call is guarded.
    pub(super) limit: Option<Duration>,
}

/// What a Proxy dispatch on `/mcp` answers.
pub(super) enum McpAnswer {
    /// A result the gateway shapes as Python's `call_tool` shapes it.
    Shaped(Value),
    /// An MCP tool result, answered as it stands, as the SDK passes one through.
    ToolResult(Value),
}

/// Dispatches `leg` through `backend`, holding `effect` until the endpoint has answered, and
/// completes a dispatched result through `hook`: the pair the endpoint ran in is checked
/// against the scope, then the after phase and offload.
///
/// Only the wait for the endpoint is bounded by the wrapper's limit. `None` means the limit
/// passed first: nothing was completed, and the effect is released. Once a reply is in
/// hand, completion runs to its end, so no after frame or result write follows an answer.
pub(super) async fn dispatch_mcp<E>(
    backend: &ProxyBackend,
    hook: &dyn PostDispatch,
    leg: McpLeg<'_>,
    effect: E,
) -> Option<McpAnswer> {
    let (context, call) = (leg.proxy.context, leg.proxy.call);
    let sent = backend.call(leg.proxy);
    let replied = match leg.limit {
        Some(limit) => tokio::time::timeout(limit, sent).await.ok()?,
        None => sent.await,
    };
    drop(effect);
    Some(match replied {
        Ok(Proxied::Answered(answer)) => McpAnswer::Shaped(answer),
        Ok(Proxied::Dispatched(dispatched)) => {
            let Dispatched {
                fin,
                result,
                session_id,
                project_id,
                tool_result,
                reply,
            } = *dispatched;
            let finish = Finish {
                served: Served::Mcp,
                context,
                caller: leg.caller,
                fin: &fin,
                dispatched_pair: DispatchedPair {
                    session_id: session_id.as_deref(),
                    project_id: project_id.as_deref(),
                },
                enforce: true,
                offload: true,
                cli_internal: false,
                intent: leg.intent,
                form: if tool_result {
                    ResultForm::CallToolResult
                } else {
                    ResultForm::Plain
                },
            };
            let completed = completion::finish(hook, finish, result).await;
            drop(reply);
            // Completion may replace the result with an envelope or a failure, which is
            // shaped; a tool result it left standing passes through.
            let standing = completed.get("content").is_some_and(Value::is_array)
                && completed.get("error_code").is_none();
            if tool_result && standing {
                McpAnswer::ToolResult(legacy_tool_result(completed))
            } else {
                McpAnswer::Shaped(completed)
            }
        }
        Err(error) => McpAnswer::Shaped(error_answer(call, &error)),
    })
}

/// The intercepted MCP versions use the SDK's legacy tool-result model. Its typed fields omit
/// nulls, while the dictionaries carried in `structuredContent` and `_meta` remain opaque.
pub(super) fn legacy_tool_result(mut result: Value) -> Value {
    let Some(result_fields) = result.as_object_mut() else {
        return result;
    };
    result_fields.retain(|name, value| {
        matches!(
            name.as_str(),
            "content" | "isError" | "structuredContent" | "_meta"
        ) && !value.is_null()
    });
    if let Some(blocks) = result_fields
        .get_mut("content")
        .and_then(Value::as_array_mut)
    {
        for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
            block.retain(|_, value| !value.is_null());
            omit_model_nulls(block.get_mut("annotations"));
            match block.get("type").and_then(Value::as_str) {
                Some("resource") => omit_model_nulls(block.get_mut("resource")),
                Some("resource_link") => {
                    if let Some(icons) = block.get_mut("icons").and_then(Value::as_array_mut) {
                        for icon in icons {
                            omit_model_nulls(Some(icon));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    result
}

fn omit_model_nulls(value: Option<&mut Value>) {
    if let Some(fields) = value.and_then(Value::as_object_mut) {
        fields.retain(|_, value| !value.is_null());
    }
}

/// One Proxy dispatch on a REST route.
pub(super) struct RestLeg<'a> {
    pub(super) proxy: ProxyCall<'a>,
    pub(super) caller: &'a CanonicalCall,
    pub(super) served: Served,
    /// Whether the policy pass ran, so the after phase runs.
    pub(super) enforce: bool,
    pub(super) offload: bool,
    pub(super) intent: Option<&'a str>,
}

/// Dispatches `leg` through `backend` and completes a dispatched result through `hook`.
/// A call sent with no policy pass has no authorized scope yet: its scope is its authority
/// with the pair the endpoint dispatched in, so completion stores a result there.
pub(super) async fn dispatch_rest(
    backend: &ProxyBackend,
    hook: &dyn PostDispatch,
    leg: RestLeg<'_>,
) -> RestAnswer {
    let (context, call) = (leg.proxy.context, leg.proxy.call);
    let cli_internal = matches!(
        leg.proxy.surface,
        Surface::Rest {
            cli_internal: true,
            ..
        }
    );
    let request = match request(&leg.proxy) {
        Ok(request) => request,
        Err(answer) => return RestAnswer::answered(answer),
    };
    // The decided request is checked against the outbound bound itself, so a decision that
    // grew it past the bound sends nothing and runs no after phase.
    let encoded = serde_json::to_string(&request).unwrap_or_default();
    if encoded.len() > REQUEST_MAX_BYTES {
        return RestAnswer {
            result: rest_shapes::request_too_large(
                &call.server,
                &call.tool,
                encoded.chars().count(),
            ),
            form: RestForm::RequestTooLarge,
        };
    }
    drop(encoded);
    let dispatched = match backend.send(leg.proxy, request).await {
        Err(CompatError::Unavailable) => {
            return RestAnswer {
                result: Value::Null,
                form: RestForm::BackendUnavailable,
            };
        }
        Ok(Proxied::Answered(answer)) => return RestAnswer::answered(answer),
        Ok(Proxied::Dispatched(dispatched)) => *dispatched,
        // Python's admission gate refused before any route ran: nothing was dispatched.
        Err(error) if error.is_shutdown_refusal() => {
            return RestAnswer {
                result: Value::Null,
                form: RestForm::ShutdownRefusal,
            };
        }
        // An endpoint that failed unexpectedly is the route's own unexpected error.
        Err(CompatError::Status(status, _)) if status >= 500 => {
            return RestAnswer {
                result: Value::Null,
                form: RestForm::InternalError,
            };
        }
        Err(error) => return RestAnswer::plain(error_answer(call, &error)),
    };
    let Dispatched {
        fin,
        result,
        session_id,
        project_id,
        tool_result,
        reply,
    } = dispatched;
    if context.authorized_scope.get().is_none()
        && let Some(authority) = context.effect_authority.clone()
    {
        let scope = AuthorizedScope::new(
            authority,
            session_id.clone(),
            project_id.clone(),
            project_id.clone(),
        );
        // The context is this call's own, so the scope is unset until this one write.
        let _ = context.authorized_scope.set(scope);
    }
    let finish = Finish {
        served: leg.served,
        context,
        caller: leg.caller,
        fin: &fin,
        dispatched_pair: DispatchedPair {
            session_id: session_id.as_deref(),
            project_id: project_id.as_deref(),
        },
        enforce: leg.enforce,
        offload: leg.offload,
        cli_internal,
        intent: leg.intent,
        form: if tool_result {
            ResultForm::CallToolResult
        } else {
            ResultForm::Plain
        },
    };
    let completed = completion::finish(hook, finish, result).await;
    drop(reply);
    // Completion may replace a tool result with an envelope or a failure, which is no
    // longer a tool result.
    let standing = completed.get("content").is_some_and(Value::is_array)
        && completed.get("error_code").is_none();
    RestAnswer {
        result: completed,
        form: if tool_result && standing {
            RestForm::ToolResult
        } else {
            RestForm::Plain
        },
    }
}

/// What a REST call answered: its result, and how the route shapes it.
#[derive(Debug)]
pub struct RestAnswer {
    pub result: Value,
    pub form: RestForm,
}

/// How a REST route shapes a call's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestForm {
    /// A result that is not an MCP tool result.
    Plain,
    /// An MCP tool result.
    ToolResult,
    /// The too-large answer to a request over the outbound bound, answered as it stands.
    RequestTooLarge,
    /// What the endpoint or the op answered for a call that was not dispatched.
    Answered,
    /// An unexpected endpoint failure.
    InternalError,
    /// Python's admission gate refused the call before any route ran, once the stop closed
    /// admission.
    ShutdownRefusal,
    /// The compatibility endpoint was unreachable before dispatch.
    BackendUnavailable,
    /// The HTTP owner's deadline elapsed before the gateway admitted dispatch.
    DeadlineElapsed,
}

impl RestAnswer {
    /// A result that is not an MCP tool result.
    pub fn plain(result: Value) -> Self {
        Self {
            result,
            form: RestForm::Plain,
        }
    }

    /// The answer to a Proxy call the endpoint or the op answered without a dispatch.
    fn answered(result: Value) -> Self {
        Self {
            result,
            form: RestForm::Answered,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_tool_result_omits_nulls_from_nested_models() {
        let answer = legacy_tool_result(json!({
            "content": [
                {"type": "text", "text": "fixture", "annotations": null, "_meta": null},
                {"type": "resource", "annotations": {"priority": 0.5, "audience": null},
                 "resource": {"uri": "fixture:///file", "text": "fixture", "mimeType": null}},
            ],
            "isError": false,
        }));
        assert_eq!(
            answer,
            json!({
                "content": [
                    {"type": "text", "text": "fixture"},
                    {"type": "resource", "annotations": {"priority": 0.5},
                     "resource": {"uri": "fixture:///file", "text": "fixture"}},
                ],
                "isError": false,
            })
        );
    }

    #[test]
    fn legacy_tool_result_preserves_nulls_in_opaque_dictionaries() {
        let answer = json!({
            "content": [{"type": "text", "text": "fixture", "_meta": {"state": null}}],
            "structuredContent": {"state": null, "nested": {"state": null}},
            "_meta": {"state": null},
        });
        assert_eq!(legacy_tool_result(answer.clone()), answer);
    }

    #[test]
    fn legacy_tool_result_omits_the_modern_result_type() {
        assert_eq!(
            legacy_tool_result(json!({"content": [], "resultType": "complete"})),
            json!({"content": []})
        );
    }

    #[test]
    fn legacy_tool_result_omits_nulls_from_resource_link_icons() {
        let answer = legacy_tool_result(json!({
            "content": [{
                "type": "resource_link", "name": "fixture", "uri": "fixture:///resource",
                "icons": [
                    {"src": "fixture:///i", "mimeType": null, "sizes": null, "theme": null},
                    {"src": "fixture:///j", "mimeType": "image/png", "sizes": ["any"], "theme": "dark"},
                ],
            }],
        }));
        assert_eq!(
            answer,
            json!({
                "content": [{
                    "type": "resource_link", "name": "fixture", "uri": "fixture:///resource",
                    "icons": [
                        {"src": "fixture:///i"},
                        {"src": "fixture:///j", "mimeType": "image/png", "sizes": ["any"], "theme": "dark"},
                    ],
                }],
            }),
        );
    }
}
