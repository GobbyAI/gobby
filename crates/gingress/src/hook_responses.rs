//! The door's own answers: refusals, retry envelopes and the fail-safe and graceful
//! bodies it builds without the adapter (Python's `hook_responses.py`).
//!
//! The graceful and fail-safe block bodies render in the provider's grammar, as Python's do.
//! A failure before the adapter exists keeps the route's provider-neutral block.

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};
use gobby_core::hook_ledger::{EpochScope, HookMachineMismatch};
use gobby_core::telemetry::Telemetry;
use gobby_workflows::event::{HookDecision, HookResponse};
use gobby_workflows::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::adapters::Adapter;
use crate::adapters::agy::{AgyAdapter, AgyAdmission, strip_unbudgeted_force_continue};
use crate::adapters::capabilities::{ContextChannel, provider_capabilities};
use crate::adapters::claude::ClaudeAdapter;
use crate::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use crate::adapters::degradation::{AdapterDegradation, AdapterDegradationKind};
use crate::adapters::droid::DroidAdapter;
use crate::adapters::git::GitAdapter;
use crate::adapters::grok::GrokAdapter;
use crate::adapters::help_routing::{HelpRouting, SkillExpansion};
use crate::pipeline::response::record_adapter_degradation;

/// An AGY retry can settle the saved receipt without requesting another continuation.
pub(crate) fn saved(source: &str, hook_type: &str, body: Value) -> Response<Body> {
    let body = match (source, hook_type, body) {
        ("agy", "Stop" | "PostInvocation", Value::Object(fields)) => {
            Value::Object(strip_unbudgeted_force_continue(fields, None))
        }
        (_, _, body) => body,
    };
    json(StatusCode::OK, &body)
}

/// The verdict header a live decision's answer carries once the rule pass has bound it.
pub const VERDICT_HEADER: &str = "x-gobby-hook-verdict";

/// Hook types whose failures must block for safety (Python's `FAIL_SAFE_HOOK_TYPES`).
const FAIL_SAFE_HOOK_TYPE: &str = "stop";

/// A JSON response with `status`.
pub fn json(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// FastAPI's `HTTPException` shape.
pub fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json(status, &json!({"detail": message}))
}

/// 403: the envelope does not name the admitted machine.
pub fn machine_mismatch() -> Response<Body> {
    json(
        StatusCode::FORBIDDEN,
        &json!({"code": HookMachineMismatch::CODE}),
    )
}

/// 503 with no retry fields: no adapter execution is bound. It is never an allow.
pub fn manager_unavailable() -> Response<Body> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "HookManager not initialized",
    )
}

/// 503 retry envelope of `kind`.
pub fn retry(kind: &str) -> Response<Body> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({"status": "retry", "retry_kind": kind}),
    )
}

/// 503 ingress backpressure retry with its `reason`.
pub fn backpressure(reason: &str) -> Response<Body> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({"status": "retry", "retry_kind": "ingress_backpressure", "reason": reason}),
    )
}

/// 409 for a duplicate envelope the ledger will not run again.
pub fn duplicate(status: &str, reason: &str) -> Response<Body> {
    json(
        StatusCode::CONFLICT,
        &json!({"status": status, "reason": reason}),
    )
}

/// An answer that lets the tool proceed and says why, in `source`'s grammar for `hook_type`
/// (`_graceful_error_response`).
pub fn graceful(source: &str, hook_type: &str, error: &str) -> Map<String, Value> {
    graceful_recorded(Telemetry::global(), source, hook_type, error)
}

/// [`graceful`], recording its degradation on `telemetry` (hook_responses.py:47-53).
fn graceful_recorded(
    telemetry: &Telemetry,
    source: &str,
    hook_type: &str,
    error: &str,
) -> Map<String, Value> {
    let sent = if source.is_empty() { "claude" } else { source };
    let message =
        format!("Gobby hook error (non-fatal): {error}. Tool execution will proceed normally.");
    // An unknown provider routes and renders as Claude (hook_responses.py:55-61).
    let (provider, capabilities) = match provider_capabilities(sent) {
        Some(capabilities) => (sent, Some(capabilities)),
        None => ("claude", provider_capabilities("claude")),
    };
    // The provider label is the source as sent, as Python's is; Envelope::parse refuses an
    // unsupported source first (envelope.rs:66-69, UnsupportedSource). The hook_type label
    // is the sent hook type only when the routed provider declares it, else "unknown".
    let label = capabilities
        .and_then(|capabilities| capabilities.get_hook(hook_type))
        .map_or("unknown", |_| hook_type);
    record_adapter_degradation(
        telemetry,
        AdapterDegradation {
            provider: sent,
            hook_type: label,
            kind: AdapterDegradationKind::GracefulError,
            response_field: "context",
            destination_channel: "provider_capability",
            detail: None,
        },
    );
    let channel = capabilities.map_or(ContextChannel::None, |capabilities| {
        capabilities.context_channel_for(hook_type)
    });
    let response = if channel == ContextChannel::None {
        HookResponse {
            system_message: Some(message.clone()),
            ..HookResponse::default()
        }
    } else {
        HookResponse {
            context: Some(message.clone()),
            ..HookResponse::default()
        }
    };
    // A provider translation that renders nothing falls to Claude's, then to the Claude
    // contract's shape (hook_responses.py:68-118). Git renders as Claude here.
    let routed = if provider == "git" {
        None
    } else {
        translate(provider, hook_type, response.clone())
    };
    routed
        .or_else(|| translate("claude", hook_type, response))
        .unwrap_or_else(|| claude_contract_fallback(hook_type, message))
}

/// `response` in `provider`'s grammar for `hook_type`; `None` for a provider with no adapter
/// here or a translation that fails.
fn translate(
    provider: &str,
    hook_type: &str,
    response: HookResponse,
) -> Option<Map<String, Value>> {
    let scope = EpochScope::Local;
    let (local, mut node) = (LocalCheckout::default(), NoNode);
    match provider {
        "droid" => DroidAdapter::new(scope, &NoHelp)
            .translate_response(hook_type, response)
            .ok(),
        "agy" => AgyAdapter::new(scope, AgyAdmission::default(), &NoHelp)
            .translate_response(hook_type, response)
            .ok(),
        "codex" => {
            let mut checkout = CheckoutReads::new(scope, "", &local, &mut node);
            CodexAdapter::new(hook_type, scope, &mut checkout, &NoObservations)
                .translate_from_hook_response(response)
                .ok()
        }
        "grok" => GrokAdapter::new(scope)
            .translate_response(hook_type, response)
            .ok(),
        "claude" => {
            let mut checkout = CheckoutReads::new(scope, "", &local, &mut node);
            ClaudeAdapter::new(hook_type, scope, &mut checkout)
                .translate_from_hook_response(response)
                .ok()
        }
        "git" => GitAdapter.translate_from_hook_response(response).ok(),
        _ => None,
    }
}

/// `{"continue": true}`, with the text as additional context where Claude's contract for
/// `hook_type` allows it (hook_responses.py:110-118).
fn claude_contract_fallback(hook_type: &str, message: String) -> Map<String, Value> {
    let mut fallback = object(json!({"continue": true}));
    let contract = provider_capabilities("claude").and_then(|claude| {
        let hook = claude.get_hook(hook_type)?;
        let name = claude
            .hook_aliases
            .iter()
            .find_map(|(alias, canonical)| (*canonical == hook.hook_name).then_some(*alias))?;
        (hook.context_channel == ContextChannel::AdditionalContext).then_some(name)
    });
    if let Some(name) = contract {
        fallback.insert(
            "hookSpecificOutput".into(),
            json!({"hookEventName": name, "additionalContext": message}),
        );
    }
    fallback
}

/// The graceful translation reads no checkout: a node read fails closed.
struct NoNode;

impl NodeCheckoutBackend for NoNode {
    fn read(
        &mut self,
        _machine_id: Uuid,
        _request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

/// The graceful translation observes no Codex session.
struct NoObservations;

impl CodexObservations for NoObservations {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        None
    }
    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        None
    }
    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        None
    }
}

/// The graceful translation routes no prompt.
struct NoHelp;

impl HelpRouting for NoHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }
    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

/// A fail-safe block in `source`'s grammar for `hook_type` (`_hook_block_response`). A source
/// with no adapter, or a failed translation, answers the neutral block, as Python's does. An
/// empty translation is sent as is, as Python sends it.
pub fn block(source: &str, hook_type: &str, reason: &str) -> Map<String, Value> {
    let response = HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason.to_owned()),
        ..HookResponse::default()
    };
    translate(source, hook_type, response).unwrap_or_else(|| neutral_block(reason))
}

/// The route's provider-neutral block (`_hook_block_response` without an adapter).
fn neutral_block(reason: &str) -> Map<String, Value> {
    object(json!({"continue": false, "decision": "block", "reason": reason}))
}

/// Whether a failure of this hook must block (`_is_fail_safe_hook`).
pub fn is_fail_safe(hook_type: &str, critical: bool) -> bool {
    critical || hook_type.to_lowercase() == FAIL_SAFE_HOOK_TYPE
}

/// The answer to an adapter failure (`_hook_exception_response`): a fail-safe hook blocks in
/// `source`'s grammar.
pub fn exception(source: &str, hook_type: &str, critical: bool, error: &str) -> Map<String, Value> {
    if !is_fail_safe(hook_type, critical) {
        return graceful(source, hook_type, error);
    }
    block(source, hook_type, &exception_reason(error))
}

/// [`exception`] for a failure before the adapter exists, such as a failed claim: a fail-safe
/// hook gets the neutral block (hooks.py:247, `_hook_block_response` with no adapter).
pub fn exception_before_adapter(
    source: &str,
    hook_type: &str,
    critical: bool,
    error: &str,
) -> Map<String, Value> {
    if !is_fail_safe(hook_type, critical) {
        return graceful(source, hook_type, error);
    }
    neutral_block(&exception_reason(error))
}

fn exception_reason(error: &str) -> String {
    format!(
        "Gobby hook evaluation failed: {error}; blocking this critical hook for safety. \
         Try again after the daemon recovers."
    )
}

/// Whether an adapter result already denies the operation (`_result_encodes_denial`).
pub fn encodes_denial(result: &Map<String, Value>) -> bool {
    let is = |value: Option<&Value>, word: &str| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| text.to_lowercase() == word)
    };
    if result.get("continue") == Some(&Value::Bool(false)) {
        return true;
    }
    if is(result.get("decision"), "block") || is(result.get("decision"), "deny") {
        return true;
    }
    if is(result.get("permissionDecision"), "deny") {
        return true;
    }
    let Some(output) = result.get("hookSpecificOutput").and_then(Value::as_object) else {
        return false;
    };
    output
        .get("decision")
        .and_then(Value::as_object)
        .and_then(|decision| decision.get("behavior"))
        == Some(&Value::String("deny".to_owned()))
        || is(output.get("permissionDecision"), "deny")
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fail_safe_tests;
