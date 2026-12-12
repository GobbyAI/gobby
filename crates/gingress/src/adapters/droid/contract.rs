//! Droid wire response shaping (Python `adapters/droid.py` `translate_from_hook_response`
//! with the hook table of `adapters/droid_contract.py`, held in the shared capabilities).

use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value};

use super::super::acp::PageContext;
use super::super::capabilities::{
    ContextChannel, HookCapability, ProviderDecisionStyle as Style, provider_capabilities,
};
use super::super::degradation::{
    AdapterDegradation, AdapterDegradationKind, ContextError, present_response_fields,
    record_unsupported_response_fields,
};
use super::super::{
    SessionMetadataOptions, normalize_adapter_response_reason, session_metadata_lines,
    system_message_has_session_banner,
};

pub(super) const PROVIDER: &str = "droid";
pub(super) const DENY_REASON_CHANNEL: &str = "permissionDecisionReason";

/// The Droid hook contract for a PascalCase hook name (`get_droid_contract`).
pub(super) fn hook(hook_type: &str) -> Option<&'static HookCapability> {
    provider_capabilities(PROVIDER)?.get_hook(hook_type)
}

/// The channel whose carried queue pages this hook's context, if it carries any. PreToolUse
/// has no context channel and folds context into a denial's reason instead.
pub(super) fn context_channel(hook_type: &str) -> Option<&'static str> {
    let hook = hook(hook_type)?;
    match (hook.decision_style, hook.context_channel) {
        (Style::PreToolUse, _) => Some(DENY_REASON_CHANNEL),
        (_, ContextChannel::AdditionalContext) => Some(ContextChannel::AdditionalContext.as_str()),
        _ => None,
    }
}

/// Ruling 44: these observing hooks render a block as their allow rendering.
fn observes(hook_type: &str) -> bool {
    matches!(hook_type, "PostToolUse" | "SubagentStop")
}

fn additional_context(
    hook: Option<&HookCapability>,
    name: &str,
    response: &HookResponse,
    page: &mut PageContext<'_>,
) -> Result<Option<String>, ContextError> {
    if !hook.is_some_and(|hook| hook.context_channel == ContextChannel::AdditionalContext) {
        return Ok(None);
    }
    let session_start = name == "SessionStart";
    let mut parts = Vec::new();
    if session_start
        && let Some(message) = response.system_message.as_ref().filter(|m| !m.is_empty())
    {
        parts.push(("system_message".to_owned(), message.clone()));
    }
    parts.extend(response.context_contributors());
    let lines = session_metadata_lines(
        &Value::Object(response.metadata.clone()),
        SessionMetadataOptions {
            session_id: !(session_start
                && system_message_has_session_banner(response.system_message.as_deref())),
            ..SessionMetadataOptions::default()
        },
    );
    if !lines.is_empty() {
        parts.push(("metadata".to_owned(), lines.join("\n")));
    }
    // Always page: a delivery with nothing fresh still carries the session's queued remainder.
    Ok(Some(page(&parts)?).filter(|text| !text.is_empty()))
}

/// Render `response` for `hook_type`. `page` pages context for this hook's
/// [`context_channel`]; a paging failure fails the whole rendering.
pub(super) fn render(
    hook_type: &str,
    response: &HookResponse,
    page: &mut PageContext<'_>,
    record: &dyn Fn(AdapterDegradation<'_>),
) -> Result<Map<String, Value>, ContextError> {
    let hook = hook(hook_type);
    record_unsupported_response_fields(
        &present_response_fields(response),
        PROVIDER,
        Some(hook_type),
        record,
    );
    let name = hook.map_or("Unknown", |hook| hook.hook_name);
    let additional = additional_context(hook, name, response, page)?;

    let mut result = Map::new();
    result.insert("continue".into(), Value::Bool(true));
    if name != "SessionStart"
        && let Some(message) = response.system_message.as_ref().filter(|m| !m.is_empty())
    {
        result.insert("systemMessage".into(), Value::String(message.clone()));
    }
    let mut output = Map::new();
    if let Some(context) = &additional {
        output.insert("additionalContext".into(), Value::String(context.clone()));
    }

    let decision = if observes(name) {
        HookDecision::Allow
    } else {
        response.decision
    };
    let denied = matches!(decision, HookDecision::Deny | HookDecision::Block);
    let reason = normalize_adapter_response_reason(
        decision.as_str(),
        response.reason.as_deref(),
        PROVIDER,
        Some(hook_type),
        record,
    );
    match hook.map_or(Style::None, |hook| hook.decision_style) {
        Style::TopLevelBlock if denied => {
            result.insert("decision".into(), Value::from("block"));
            if let Some(reason) = reason {
                result.insert("reason".into(), Value::from(reason));
            }
        }
        Style::PreToolUse => {
            // First block wins: neither an explicit allow nor auto-approval overrides it.
            let permission = if denied {
                Some("deny")
            } else {
                response
                    .permission_decision
                    .map(|permission| match permission {
                        PermissionDecision::Allow => "allow",
                        PermissionDecision::Deny => "deny",
                    })
                    .or_else(|| response.auto_approve.then_some("allow"))
                    .or_else(|| (decision == HookDecision::Ask).then_some("ask"))
            };
            if let Some(permission) = permission {
                output.insert("permissionDecision".into(), Value::from(permission));
                let has_context = response.context.as_ref().is_some_and(|c| !c.is_empty());
                let reason = if permission == "deny" && has_context && additional.is_none() {
                    // Droid shows the model only a denial's reason, so context folds into it.
                    record(AdapterDegradation {
                        provider: PROVIDER,
                        hook_type,
                        kind: AdapterDegradationKind::ReroutedField,
                        response_field: "context",
                        destination_channel: DENY_REASON_CHANNEL,
                        detail: None,
                    });
                    let bounded = page(&response.context_contributors())?;
                    let joined = [reason.unwrap_or_default(), bounded.as_str()]
                        .into_iter()
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    Some(joined).filter(|text| !text.is_empty())
                } else {
                    reason.map(str::to_owned)
                };
                if let Some(reason) = reason {
                    output.insert("permissionDecisionReason".into(), Value::from(reason));
                }
            }
            if permission != Some("deny")
                && let Some(input) = &response.modified_input
            {
                output.insert("updatedInput".into(), Value::Object(input.clone()));
            }
        }
        Style::None if denied => {
            if let Some(reason) = reason {
                result
                    .entry("systemMessage")
                    .or_insert_with(|| Value::from(reason));
            }
        }
        _ => {}
    }
    if !output.is_empty() {
        output.insert("hookEventName".into(), Value::from(name));
        result.insert("hookSpecificOutput".into(), Value::Object(output));
    }
    Ok(result)
}
