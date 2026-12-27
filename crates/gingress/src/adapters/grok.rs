//! Grok hook adapter (Python `adapters/grok.py`).

use std::io;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::normalize_tool_outcome;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::{
    event::{
        ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
        TurnDisposition, WaitKind, WaitResolution, correlate_hook_lifecycle,
    },
    seams::{CheckoutReads, NodeCheckoutBackend},
};
use serde_json::{Map, Value, json};
use unicase::UniCase;

use super::acp::{self, AcpProvider, PageContext};
use super::capabilities::provider_capabilities;
use super::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use super::degradation::{
    AdapterDegradation, ContextEffect, ContextError, ContextPiece, page_context,
};
use super::{
    ADAPTER_EMPTY_BLOCK_REASON_SENTINEL, ToolNormalizationError, normalize_adapter_response_reason,
};
use crate::envelope::AdapterDelivery;

mod spill;

pub use spill::{GROK_SPILL_LIMIT, GrokSpillReader, read_stable};

const POLICY_BLOCK_REASON: &str = "Blocked by Gobby hook";

/// Caller-confirmed durable retention of the full denial reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DenialReasonRetention {
    DurablyRetained,
}

/// The approximate denial reason budget, in characters.
const DENIAL_REASON_LIMIT: usize = 256;

/// A denial reason within the approximate 256-character budget, intact. A longer reason never shortens:
/// with the caller's confirmed durable retention it renders as one whole marker, and without
/// it the typed `QueueUnavailable` error returns so the caller keeps the block.
pub fn render_denial_reason(
    reason: &str,
    retention: Option<DenialReasonRetention>,
) -> Result<String, ContextError> {
    if reason.chars().count() <= DENIAL_REASON_LIMIT {
        return Ok(reason.to_owned());
    }
    match retention {
        Some(DenialReasonRetention::DurablyRetained) => Ok(format!(
            "{POLICY_BLOCK_REASON}. Full denial reason retained."
        )),
        None => Err(ContextError::QueueUnavailable(vec!["denial reason".into()])),
    }
}

const GROK_TOOL_NAMES: &[(&str, &str)] = &[
    ("run_terminal_command", "Bash"),
    ("run_terminal_cmd", "Bash"),
    ("terminal", "Bash"),
    ("bash", "Bash"),
    ("read_file", "Read"),
    ("write_file", "Write"),
    ("edit_file", "Edit"),
    ("search_replace", "Edit"),
    ("grep", "Grep"),
    ("grep_search", "Grep"),
    ("glob", "Glob"),
    ("list_directory", "Ls"),
    ("ls", "Ls"),
    ("web_fetch", "Fetch"),
];

/// Grok's camel-case payload fields and their canonical names.
const FIELD_ALIASES: &[(&str, &str)] = &[
    ("sessionId", "session_id"),
    ("workspaceRoot", "workspace_root"),
    ("transcriptPath", "transcript_path"),
    ("clientIdentifier", "client_identifier"),
    ("promptId", "prompt_id"),
    ("permissionMode", "permission_mode"),
    ("toolName", "tool_name"),
    ("toolUseId", "tool_use_id"),
    ("toolInput", "tool_input"),
    ("toolInputTruncated", "tool_input_truncated"),
    ("toolResult", "tool_output"),
    ("toolResultTruncated", "tool_result_truncated"),
    ("errorDetails", "error_details"),
    ("lastAssistantMessage", "last_assistant_message"),
    ("stopHookActive", "stop_hook_active"),
    ("stopReason", "stop_reason"),
    ("cancelledBy", "cancelled_by"),
    ("interactionId", "interaction_id"),
    ("interactionKind", "interaction_kind"),
    ("subagentId", "subagent_id"),
    ("subagentType", "subagent_type"),
];

fn grok() -> AcpProvider {
    AcpProvider {
        source: SessionSource::Grok,
        capabilities: provider_capabilities("grok").expect("Grok capabilities are static"),
        tool_names: GROK_TOOL_NAMES,
    }
}

/// The text of a successful MCP result in Grok's wrapper.
fn mcp_text(output: &Value) -> Option<&str> {
    let output = output.as_object()?;
    if output.get("type").and_then(Value::as_str) != Some("MCP") {
        return None;
    }
    output
        .get("output")?
        .as_object()?
        .get("OkayOutput")?
        .as_str()
}

/// Whether a delivery is a post-tool hook whose MCP result names an overflow file. The caller
/// asks before it proves a session or takes a permit.
pub fn names_overflow(hook_type: &str, input: &Value) -> bool {
    matches!(
        grok().canonical_hook(hook_type),
        "post_tool_use" | "post_tool_use_failure"
    ) && input
        .get("tool_output")
        .or_else(|| input.get("toolResult"))
        .and_then(mcp_text)
        .is_some_and(|text| spill::notice_path(text).is_some())
}

/// `_normalize_event_data` before the shared ACP step. `spill` is present only for an
/// admitted local origin with a caller-bound reader.
fn grok_data(data: &mut Map<String, Value>, spill: Option<&GrokSpillReader>) {
    for &(native, canonical) in FIELD_ALIASES {
        if !data.contains_key(canonical)
            && let Some(value) = data.get(native).cloned()
        {
            data.insert(canonical.into(), value);
        }
    }
    // Catalog tools dispatch through use_tool: the hook names the resolved tool but carries
    // the wrapper input {tool_name, tool_input}. Rules see the direct call's input.
    let unwrapped = match (data.get("tool_name"), data.get("tool_input")) {
        (Some(name @ Value::String(_)), Some(Value::Object(wrapper)))
            if wrapper.get("tool_name") == Some(name) =>
        {
            wrapper
                .get("tool_input")
                .filter(|inner| inner.is_object())
                .cloned()
        }
        _ => None,
    };
    if let Some(inner) = unwrapped {
        data.insert("tool_input".into(), inner);
    }
    // MCP results wrap the proxy's JSON text; hand the text to shared normalization.
    let notice = data
        .get("tool_output")
        .and_then(mcp_text)
        .map(str::to_owned);
    let completeness = notice.and_then(|text| {
        let tool_use_id = data.get("tool_use_id").and_then(Value::as_str);
        let full = spill
            .zip(tool_use_id)
            .and_then(|(reader, id)| reader.hydrate(&text, id));
        let (output, completeness) = spill::resolve(text, full);
        data.insert("tool_output".into(), Value::String(output));
        completeness
    });
    spill::record(completeness, data);
    for (from, to) in [("subagent_id", "agent_id"), ("subagent_type", "agent_type")] {
        if let Some(value) = data.get(from).cloned() {
            data.entry(to).or_insert(value);
        }
    }
}

/// `data.get(key, data.get(fallback))`: the fallback applies only when `key` is absent.
fn get_or<'a>(data: &'a Map<String, Value>, key: &str, fallback: &str) -> Option<&'a Value> {
    match data.get(key) {
        Some(value) => Some(value),
        None => data.get(fallback),
    }
}

fn wait_kind(kind: &str) -> Option<WaitKind> {
    match UniCase::new(kind).to_folded_case().as_str() {
        "question" | "elicitation" | "mcp_elicitation" | "request_user_input" => {
            Some(WaitKind::Input)
        }
        "approval" | "permission" | "plan_approval" => Some(WaitKind::Approval),
        _ => None,
    }
}

/// Grok translation for an admitted delivery origin.
pub struct GrokAdapter<'a> {
    origin: EpochScope,
    recorder: Option<&'a dyn Fn(AdapterDegradation<'_>)>,
}

impl<'a> GrokAdapter<'a> {
    /// HOOK-3 supplies `origin` from admission; delivery JSON never sets it.
    pub fn new(origin: EpochScope) -> Self {
        Self {
            origin,
            recorder: None,
        }
    }

    /// Attach the caller-owned diagnostic sink without taking a logging dependency.
    pub fn with_degradation_recorder(
        mut self,
        recorder: &'a dyn Fn(AdapterDegradation<'_>),
    ) -> Self {
        self.recorder = Some(recorder);
        self
    }

    fn record(&self, degradation: AdapterDegradation<'_>) {
        if let Some(recorder) = self.recorder {
            recorder(degradation);
        }
    }

    /// `GrokAdapter.translate_to_hook_event`. A spill file is read only for a local origin
    /// with a caller-bound `spill` reader; a node origin or a missing binding reads nothing.
    pub fn translate_event<B: NodeCheckoutBackend>(
        &self,
        delivery: &AdapterDelivery<'_>,
        checkout: &mut CheckoutReads<'_, B>,
        spill: Option<&GrokSpillReader>,
    ) -> io::Result<Option<HookEvent>> {
        let input = delivery.input_data.as_object();
        let hook_type = if delivery.hook_type.is_empty() {
            input
                .and_then(|input| {
                    ["hook_event_name", "hookEventName"]
                        .iter()
                        .filter_map(|key| input.get(*key)?.as_str())
                        .find(|name| !name.is_empty())
                })
                .unwrap_or_default()
        } else {
            delivery.hook_type
        };
        let provider = grok();
        let canonical = provider.canonical_hook(hook_type);
        let spill = spill.filter(|_| self.origin == EpochScope::Local);
        let mut event = acp::translate_event(&provider, canonical, delivery, checkout, |data| {
            grok_data(data, spill);
        })
        .map_err(|error| ToolNormalizationError {
            provider: "Grok",
            error,
        })
        .map_err(io::Error::other)?;
        event
            .metadata
            .insert("_native_hook_type".into(), Value::from(hook_type));
        if canonical == "post_tool_use_failure" {
            event
                .metadata
                .insert("is_failure".into(), Value::Bool(true));
            normalize_tool_outcome(
                &event.data,
                Some(false),
                Some("grok.hook:post_tool_use_failure"),
            )
            .writes
            .apply(&mut event.data);
        }
        correlate_hook_lifecycle(&mut event);
        let waiting = event
            .lifecycle
            .wait_token
            .as_deref()
            .is_some_and(|token| !token.is_empty());
        let lifecycle = &mut event.lifecycle;
        let data = &event.data;
        match canonical {
            "stop" => {
                let reason = get_or(data, "stop_reason", "reason").and_then(Value::as_str);
                lifecycle.turn_disposition = if reason == Some("end_turn") {
                    TurnDisposition::Completed
                } else {
                    TurnDisposition::EndedNonUser
                };
            }
            "stop_cancelled" => {
                let reason = get_or(data, "stop_reason", "reason").and_then(Value::as_str);
                let cancelled_by = data.get("cancelled_by").and_then(Value::as_str);
                if reason == Some("user_interrupt") && cancelled_by == Some("user") {
                    event.event_type = HookEventType::Interrupt;
                    lifecycle.turn_disposition = TurnDisposition::UserInterrupted;
                } else {
                    lifecycle.turn_disposition = TurnDisposition::EndedNonUser;
                }
            }
            "pending_interaction" if waiting => {
                if let Some(kind) = get_or(data, "interaction_kind", "kind").and_then(Value::as_str)
                    && let Some(kind) = wait_kind(kind)
                {
                    lifecycle.wait_kind = Some(kind);
                }
            }
            "interaction_resolved" if waiting => {
                lifecycle.wait_resolution = Some(WaitResolution::Ambiguous);
            }
            _ => {}
        }
        Ok(Some(event))
    }

    /// The response for callers holding the session's carried context queue. `pending` is
    /// that queue, absent when it cannot be read; `effect` reports paging and stages the
    /// remainder. A failure means no context can ship without losing some.
    pub fn render_with_context(
        &self,
        hook_type: &str,
        response: &HookResponse,
        pending: Option<Vec<ContextPiece>>,
        limit: usize,
        mut effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, ContextError> {
        let mut pending = Some(pending);
        self.render(hook_type, response, &mut |parts: &[ContextPart]| {
            page_context(parts, pending.take().flatten(), limit, &mut effect)
        })
    }

    /// The response without a carried context queue. Context that does not fit in one page
    /// returns the paging error and renders nothing, so context is never shortened; the
    /// caller keeps the decision. HOOK-3 binds [`Self::render_with_context`] instead.
    pub fn translate_response(
        &self,
        hook_type: &str,
        response: HookResponse,
    ) -> Result<Map<String, Value>, ContextError> {
        self.render(hook_type, &response, &mut |parts: &[ContextPart]| {
            page_context(parts, None, ADDITIONAL_CONTEXT_LIMIT, |_| Ok(()))
        })
    }

    /// `_stop_keep_working_context`.
    fn keep_working(
        response: &HookResponse,
        canonical: &str,
        page: &mut PageContext<'_>,
    ) -> Result<Map<String, Value>, ContextError> {
        let name = if canonical == "stop" {
            "Stop"
        } else {
            "SubagentStop"
        };
        let context = page(&response.context_contributors())?;
        Ok(Map::from_iter([
            ("continue".into(), Value::Bool(true)),
            (
                "hookSpecificOutput".into(),
                json!({"hookEventName": name, "additionalContext": context}),
            ),
        ]))
    }

    /// `GrokAdapter.translate_from_hook_response`, with SubagentStop observing (ruling 44).
    fn render(
        &self,
        hook_type: &str,
        response: &HookResponse,
        page: &mut PageContext<'_>,
    ) -> Result<Map<String, Value>, ContextError> {
        let provider = grok();
        let canonical = provider.canonical_hook(hook_type);
        let denied = matches!(response.decision, HookDecision::Deny | HookDecision::Block);
        let has_context = response
            .context
            .as_deref()
            .is_some_and(|text| !text.is_empty());
        let continue_only = || Map::from_iter([("continue".into(), Value::Bool(true))]);

        if canonical == "user_prompt_submit" && denied {
            let reason = [&response.reason, &response.context]
                .into_iter()
                .flatten()
                .find(|text| !text.is_empty())
                .map_or(POLICY_BLOCK_REASON, String::as_str);
            return Ok(Map::from_iter([
                ("decision".into(), Value::from("block")),
                ("reason".into(), Value::from(reason)),
            ]));
        }
        if provider.event_hook(canonical).is_some()
            && !matches!(canonical, "pre_tool_use" | "stop" | "subagent_stop")
        {
            // Grok honors only decision=block and reports an explicit allow as a failed
            // hook, so neutral responses omit the decision.
            return Ok(continue_only());
        }
        if matches!(canonical, "stop" | "subagent_stop") {
            // SubagentStop observes (ruling 44): a block renders as its allow rendering.
            if canonical == "stop" && denied {
                let reason = normalize_adapter_response_reason(
                    response.decision.as_str(),
                    response.reason.as_deref(),
                    "grok",
                    Some(hook_type),
                    |degradation| self.record(degradation),
                )
                .filter(|reason| *reason != ADAPTER_EMPTY_BLOCK_REASON_SENTINEL);
                if has_context && reason.is_none() {
                    return Self::keep_working(response, canonical, page);
                }
                let mut result = Map::from_iter([
                    ("continue".into(), Value::Bool(true)),
                    ("decision".into(), Value::from("block")),
                    (
                        "reason".into(),
                        Value::from(reason.unwrap_or(POLICY_BLOCK_REASON)),
                    ),
                ]);
                if has_context {
                    let mut working = Self::keep_working(response, canonical, page)?;
                    if let Some(output) = working.remove("hookSpecificOutput") {
                        result.insert("hookSpecificOutput".into(), output);
                    }
                }
                return Ok(result);
            }
            if has_context {
                return Self::keep_working(response, canonical, page);
            }
            return Ok(continue_only());
        }

        let refused = denied || response.permission_decision == Some(PermissionDecision::Deny);
        // Grok cannot deliver context with a pre-tool refusal. Leave its queue untouched.
        let mut no_page = |_: &[ContextPart]| Ok(String::new());
        let page: &mut PageContext<'_> = if canonical == "pre_tool_use" && refused {
            &mut no_page
        } else {
            page
        };
        let mut result = acp::render_response(&provider, hook_type, response, page, &|event| {
            self.record(event);
        })?;
        if canonical != "pre_tool_use" {
            for field in ["hookSpecificOutput", "additionalContext", "systemMessage"] {
                result.remove(field);
            }
            return Ok(result);
        }
        result.remove("systemMessage");
        let mut permission = match response.permission_decision {
            Some(decision) => Some(if decision == PermissionDecision::Deny {
                "deny"
            } else {
                "allow"
            }),
            None => response.auto_approve.then_some("allow"),
        };
        if refused {
            result.insert("decision".into(), Value::from("deny"));
            if permission.is_some() {
                permission = Some("deny");
            }
        }
        let rewrite = response.modified_input.as_ref().filter(|_| !refused);
        if permission.is_some() || rewrite.is_some() {
            let output = result
                .entry("hookSpecificOutput")
                .or_insert_with(|| json!({"hookEventName": canonical}));
            if let Value::Object(output) = output {
                if let Some(permission) = permission {
                    output.insert("permissionDecision".into(), Value::from(permission));
                }
                if let Some(input) = rewrite {
                    output.insert("updatedInput".into(), Value::Object(input.clone()));
                }
            }
        }
        if result.get("hookSpecificOutput") == Some(&json!({"hookEventName": canonical})) {
            result.remove("hookSpecificOutput");
        }
        if response.decision == HookDecision::Allow && !refused {
            result.remove("decision");
        }
        Ok(result)
    }
}

#[cfg(test)]
mod denial_reason_tests {
    use super::{ContextError, DenialReasonRetention, render_denial_reason};

    #[test]
    fn intact_reason_preserves_provider_budget_boundary() {
        let reason = "é".repeat(256);
        assert_eq!(render_denial_reason(&reason, None), Ok(reason));
    }

    #[test]
    fn retained_reason_uses_complete_marker() {
        let reason = "The requested operation is unavailable. ".repeat(10);
        assert_eq!(
            render_denial_reason(&reason, Some(DenialReasonRetention::DurablyRetained)),
            Ok("Blocked by Gobby hook. Full denial reason retained.".into()),
        );
    }

    #[test]
    fn unavailable_retention_returns_typed_error() {
        let reason = "The requested operation is unavailable. ".repeat(10);
        assert_eq!(
            render_denial_reason(&reason, None),
            Err(ContextError::QueueUnavailable(vec!["denial reason".into()])),
        );
    }
}

#[cfg(test)]
mod carried_context_tests {
    use super::{EpochScope, GrokAdapter, HookResponse, Value, json};

    #[test]
    fn carried_context_has_event_framing() {
        let adapter = GrokAdapter::new(EpochScope::Local);
        let response = adapter
            .render("pre_tool_use", &HookResponse::default(), &mut |parts| {
                assert!(parts.is_empty());
                Ok("carried context".into())
            })
            .expect("synthetic carried page renders");
        assert_eq!(
            Value::Object(response),
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "pre_tool_use", "additionalContext": "carried context"
            }})
        );
    }

    #[test]
    fn empty_carried_context_keeps_neutral_response() {
        let adapter = GrokAdapter::new(EpochScope::Local);
        let response = adapter
            .render("pre_tool_use", &HookResponse::default(), &mut |parts| {
                assert!(parts.is_empty());
                Ok(String::new())
            })
            .expect("empty synthetic page renders");
        assert_eq!(Value::Object(response), json!({"continue": true}));
    }
}
