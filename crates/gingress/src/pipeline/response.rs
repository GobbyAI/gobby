//! Manager-owned response diagnostics.

use gobby_core::postgres_pool::FenceCapture;
use gobby_core::telemetry::Telemetry;
use gobby_workflows::event::{ContextPart, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::Value;

use super::{DispatchError, ordering::DispatchPorts};
use crate::adapters::degradation::{AdapterDegradation, AdapterDegradationKind};

#[cfg(test)]
mod tests;

/// Complete the CLI response separately from observer-only enrichment when
/// the rule, webhook, or session-start decision must remain unchanged.
pub(super) async fn complete_response(
    ports: &DispatchPorts<'_>,
    event: &mut HookEvent,
    mut response: HookResponse,
    rule: Option<HookResponse>,
    preserve_original: bool,
    suppress_webhooks: bool,
) -> Result<HookResponse, DispatchError> {
    if let Some(startup) = event.metadata.remove("_startup_context")
        && let Ok(parts) = serde_json::from_value::<Vec<ContextPart>>(startup)
    {
        response.add_context(parts, true);
    }
    let startup_message = event.metadata.remove("_startup_system_message");
    if response.system_message.is_none() {
        response.system_message = startup_message
            .as_ref()
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_owned);
    }
    event.data.remove("_input_coerced");
    event.data.remove("_raw_tool_input");
    let carries_validated_apply = event
        .data
        .remove("_validated_apply_command")
        .is_some_and(|value| !value.is_null());
    // The rule result is typed; never accept response overrides from delivery
    // metadata. Remove the Python-internal fields from the observer event.
    event.metadata.remove("_modified_input");
    event.metadata.remove("_auto_approve");
    event.metadata.remove("_rule_response_fields");
    let workflow_context = rule
        .as_ref()
        .map(HookResponse::context_contributors)
        .unwrap_or_default();
    if !preserve_original && let Some(rule) = rule {
        apply_rule_fields(&mut response, rule);
    }
    let mut observer = if preserve_original {
        Some(response.clone())
    } else {
        None
    };
    let enriched = observer.as_mut().unwrap_or(&mut response);
    if let Some(tool) = event.data.get("tool_name").and_then(Value::as_str) {
        enriched
            .metadata
            .entry("_normalized_tool_name")
            .or_insert_with(|| Value::String(tool.into()));
    }
    // The decision is made. What the cutoff ends from here on only adds to it.
    let enrich = ports.observers.enrich(event, enriched, &workflow_context);
    match FenceCapture::cut(enrich).await {
        Ok(Ok(())) => {}
        Ok(Err(error @ DispatchError::SeamUnavailable)) => return Err(error),
        Ok(Err(_)) => tracing::warn!("hook response enrichment failed"),
        Err(_) => tracing::warn!("hook response enrichment was cut at the hook's cutoff"),
    }
    if !preserve_original
        && event.source == SessionSource::Grok
        && event.event_type == HookEventType::PostCompact
        && !workflow_context.is_empty()
    {
        // PostCompact cannot carry context to Grok directly. Give the pending owner
        // any rule context that enrichment did not already add to the response.
        let existing = response.context_contributors();
        response.add_context(
            workflow_context
                .into_iter()
                .filter(|part| !existing.contains(part)),
            false,
        );
    }
    // Grok processes the actual CLI response. Observer-only enrichment must
    // never affect its preserved decision and reason.
    let original_decision = response.decision;
    let original_reason = response.reason.clone();
    let processed = FenceCapture::cut(ports.grok.process_response(event, &mut response)).await;
    if !matches!(processed, Ok(Ok(_))) {
        if matches!(
            original_decision,
            gobby_workflows::event::HookDecision::Block
                | gobby_workflows::event::HookDecision::Deny
        ) {
            response.decision = original_decision;
            response.reason.clone_from(&original_reason);
        }
        tracing::warn!("Grok pending-context processing failed");
    }
    if let Some(observer) = &mut observer {
        observer.decision = original_decision;
        observer.reason = original_reason;
    }
    let enriched = observer.as_ref().unwrap_or(&response);
    let exported = if carries_validated_apply {
        Some(HookResponse {
            modified_input: None,
            ..enriched.clone()
        })
    } else {
        None
    };
    let exported = exported.as_ref().unwrap_or(enriched);
    if let Err(error) = ports.observers.broadcast(event, exported).await {
        if error == DispatchError::SeamUnavailable {
            return Err(error);
        }
        tracing::warn!("hook broadcast failed");
    }
    if !suppress_webhooks && let Err(error) = ports.webhooks.dispatch(event, exported).await {
        if error == DispatchError::SeamUnavailable {
            return Err(error);
        }
        tracing::warn!("nonblocking webhook dispatch failed");
    }
    Ok(response)
}

fn apply_rule_fields(response: &mut HookResponse, rule: HookResponse) {
    if rule
        .modified_input
        .as_ref()
        .is_some_and(|input| !input.is_empty())
    {
        response.modified_input = rule.modified_input;
        response.auto_approve = rule.auto_approve;
    }
    // Only the rule pass may set this, so a handler's own value never stands.
    response.plan_write = rule.plan_write;
    if rule.permission_decision.is_some() {
        response.permission_decision = rule.permission_decision;
    }
    if rule.updated_permissions.is_some() {
        response.updated_permissions = rule.updated_permissions;
    }
    if rule.retry {
        response.retry = true;
    }
    if rule.watch_paths.is_some() {
        response.watch_paths = rule.watch_paths;
    }
    if rule.worktree_path.is_some() {
        response.worktree_path = rule.worktree_path;
    }
    if rule.display_content.is_some() {
        response.display_content = rule.display_content;
    }
    if rule.elicitation_action.is_some() {
        response.elicitation_action = rule.elicitation_action;
    }
    if rule.elicitation_content.is_some() {
        response.elicitation_content = rule.elicitation_content;
    }
    if rule.elicitation_error.is_some() {
        response.elicitation_error = rule.elicitation_error;
    }
}

/// Record one adapter translation diagnostic: its count and a debug line.
pub fn record_adapter_degradation(telemetry: &Telemetry, degradation: AdapterDegradation<'_>) {
    count_adapter_degradation(telemetry, degradation);
    let [kind, hook_type, response_field, destination_channel] = degradation_labels(&degradation);
    tracing::debug!(
        kind,
        provider = degradation.provider,
        hook_type,
        response_field,
        destination_channel,
        detail = degradation.detail.unwrap_or_default(),
        "adapter degradation"
    );
}

/// Count one adapter translation diagnostic and log nothing, for callers on the delivery path.
pub fn count_adapter_degradation(telemetry: &Telemetry, degradation: AdapterDegradation<'_>) {
    let [kind, hook_type, response_field, destination_channel] = degradation_labels(&degradation);
    telemetry.inc_counter(
        "adapter_degradations_total",
        &[
            ("provider", degradation.provider),
            ("hook_type", hook_type),
            ("kind", kind),
            ("response_field", response_field),
            ("destination_channel", destination_channel),
        ],
        1,
    );
}

/// The kind, hook type, response field and channel labels, each with its default.
fn degradation_labels<'a>(degradation: &AdapterDegradation<'a>) -> [&'a str; 4] {
    let kind = match degradation.kind {
        AdapterDegradationKind::DroppedField => "dropped_field",
        AdapterDegradationKind::ReroutedField => "rerouted_field",
        AdapterDegradationKind::ContextPaged => "context_paged",
        AdapterDegradationKind::ReasonCompacted => "reason_compacted",
        AdapterDegradationKind::EmptyBlockSentinel => "empty_block_sentinel",
        AdapterDegradationKind::GracefulError => "graceful_error",
    };
    [
        kind,
        or_default(degradation.hook_type, "unknown"),
        or_default(degradation.response_field, "unknown"),
        or_default(degradation.destination_channel, "none"),
    ]
}

fn or_default<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() { fallback } else { value }
}
