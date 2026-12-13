//! Invocation-bound Claude hook adapter.

use std::{cell::RefCell, error::Error, io, path::Path};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::normalize_tool_outcome;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitKind,
    WaitResolution, correlate_hook_lifecycle,
};
use gobby_workflows::normalize::{ShellError, normalize_tool_fields};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};

use super::capabilities::{
    ContextChannel, HookCapability, ProviderDecisionStyle, provider_capabilities,
};
use super::degradation::{
    AdapterDegradation, ContextEffect, ContextPiece, page_context, present_response_fields,
    record_unsupported_response_fields,
};
use super::{
    Adapter, AdapterKind, SessionMetadataOptions, copy_platform_session_metadata,
    hook_event_timestamp, session_metadata_lines, system_message_has_session_banner,
};
use crate::envelope::{AdapterDelivery, truthy};

mod contract;

pub use contract::spill_path;

pub type ClaudeAdapterError = Box<dyn Error + Send + Sync>;

#[derive(Debug)]
struct ClaudeNormalizationError(ShellError);

impl std::fmt::Display for ClaudeNormalizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Claude tool normalization failed: {:?}", self.0)
    }
}

impl Error for ClaudeNormalizationError {}

type SpillReader<'a> = dyn Fn(&Path) -> io::Result<String> + 'a;
type DegradationRecorder<'a> = dyn for<'event> Fn(AdapterDegradation<'event>) + 'a;

pub struct ClaudeAdapter<'a, 'checkout, B: NodeCheckoutBackend> {
    hook_type: &'a str,
    scope: EpochScope,
    checkout: RefCell<&'a mut CheckoutReads<'checkout, B>>,
    spill_reader: Option<&'a SpillReader<'a>>,
    degradation_recorder: &'a DegradationRecorder<'a>,
}

fn hook_contract(hook_type: &str) -> Option<(&'static HookCapability, &'static str)> {
    let capabilities = provider_capabilities("claude")?;
    let hook = capabilities.get_hook(hook_type)?;
    let name = capabilities
        .hook_aliases
        .iter()
        .find_map(|(alias, canonical)| (*canonical == hook.hook_name).then_some(*alias))?;
    Some((hook, name))
}

/// Whether `hook_type` is one of the two hooks whose saved-result notice is read back.
pub fn is_post_tool(hook_type: &str) -> bool {
    matches!(
        hook_contract(hook_type),
        Some((_, "PostToolUse" | "PostToolUseFailure"))
    )
}

impl<'a, 'checkout, B: NodeCheckoutBackend> ClaudeAdapter<'a, 'checkout, B> {
    /// The caller must construct `checkout` from this same admitted `scope`.
    pub fn new(
        hook_type: &'a str,
        scope: EpochScope,
        checkout: &'a mut CheckoutReads<'checkout, B>,
    ) -> Self {
        Self {
            hook_type,
            scope,
            checkout: RefCell::new(checkout),
            spill_reader: None,
            degradation_recorder: &|_| {},
        }
    }

    /// Attach a local post-tool reader bound to the admitted session and spill root.
    /// The caller must enforce containment and a bounded, no-follow regular-file read.
    pub fn with_spill_reader(mut self, reader: &'a SpillReader<'a>) -> Self {
        self.spill_reader = Some(reader);
        self
    }

    /// Attach the caller-owned diagnostic sink without taking a logging dependency.
    pub fn with_degradation_recorder(mut self, recorder: &'a DegradationRecorder<'a>) -> Self {
        self.degradation_recorder = recorder;
        self
    }

    pub fn render_with_context(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        limit: usize,
        effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, ClaudeAdapterError> {
        let (capability, name) = match hook_contract(self.hook_type) {
            Some((hook, name)) => (Some(hook), name),
            None => (None, "Unknown"),
        };
        record_unsupported_response_fields(
            &present_response_fields(&response),
            "claude",
            Some(self.hook_type),
            self.degradation_recorder,
        );
        let mut output = Map::new();
        let mut hook_output = Map::new();
        if capability
            .is_some_and(|hook| hook.decision_style == ProviderDecisionStyle::DisplayContent)
        {
            if let Some(content) = response.display_content {
                output.insert(
                    "hookSpecificOutput".into(),
                    json!({"hookEventName": name, "displayContent": content}),
                );
            }
            return Ok(output);
        }
        output.insert("continue".into(), Value::Bool(true));
        if name != "SessionStart"
            && let Some(message) = response
                .system_message
                .as_ref()
                .filter(|text| !text.is_empty())
        {
            output.insert("systemMessage".into(), Value::String(message.clone()));
        }
        if capability.is_some_and(|hook| hook.context_channel == ContextChannel::AdditionalContext)
        {
            let mut parts = Vec::new();
            if name == "SessionStart"
                && let Some(message) = response
                    .system_message
                    .as_ref()
                    .filter(|text| !text.is_empty())
            {
                parts.push(("system_message".into(), message.clone()));
            }
            parts.extend(response.context_contributors());
            let metadata = session_metadata_lines(
                &Value::Object(response.metadata.clone()),
                SessionMetadataOptions {
                    session_id: !(name == "SessionStart"
                        && system_message_has_session_banner(response.system_message.as_deref())),
                    ..SessionMetadataOptions::default()
                },
            );
            if !metadata.is_empty() {
                parts.push(("metadata".into(), metadata.join("\n")));
            }
            let context = page_context(&parts, pending, limit, effect)?;
            if !context.is_empty() {
                hook_output.insert("additionalContext".into(), Value::String(context));
            }
        }
        contract::render_decision(
            &mut output,
            &mut hook_output,
            capability,
            self.hook_type,
            &response,
            self.degradation_recorder,
        );
        if !hook_output.is_empty() {
            hook_output.insert("hookEventName".into(), Value::String(name.into()));
            output.insert("hookSpecificOutput".into(), Value::Object(hook_output));
        }
        Ok(output)
    }
}

impl<B: NodeCheckoutBackend> Adapter for ClaudeAdapter<'_, '_, B> {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = ClaudeAdapterError;

    fn kind(&self) -> AdapterKind {
        AdapterKind::ClaudeCode
    }

    fn translate_to_hook_event(
        &self,
        delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<HookEvent>, Self::Error> {
        let raw = delivery.input_data.as_object().cloned().unwrap_or_default();
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
        let session_id = text("session_id").unwrap_or_default();
        let mut data = raw.clone();
        data.remove("_tool_outcome_locked");
        data.remove("_tool_outcome_trust");
        let (event_type, name) = hook_contract(delivery.hook_type).map_or(
            (HookEventType::Notification, delivery.hook_type),
            |(hook, name)| {
                (
                    HookEventType::from_wire(hook.event_type)
                        .unwrap_or(HookEventType::Notification),
                    name,
                )
            },
        );
        let post_tool = is_post_tool(delivery.hook_type);
        if self.checkout.borrow().node_origin() != matches!(self.scope, EpochScope::Remote(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkout origin does not match admitted delivery",
            )
            .into());
        }
        if post_tool
            && self.scope == EpochScope::Local
            && let Some(reader) = self.spill_reader
            && let Some(path) = data
                .get("tool_response")
                .and_then(Value::as_str)
                .and_then(|notice| contract::spill_path(notice, &session_id))
        {
            match reader(path) {
                Ok(text) => {
                    data.insert("tool_response".into(), Value::String(text));
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    return Err(error.into());
                }
                Err(_) => {}
            }
        }
        {
            let mut checkout = self.checkout.borrow_mut();
            normalize_tool_fields(&mut **checkout, &mut data, true)
                .map_err(ClaudeNormalizationError)?;
        }
        if !data.get("prompt").is_some_and(truthy)
            && let Some(prompt) = data
                .get("user_prompt")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        {
            data.insert("prompt".into(), json!(prompt));
        }
        let mut metadata = Map::new();
        metadata.insert("_native_hook_type".into(), json!(delivery.hook_type));
        if post_tool {
            let succeeded = name == "PostToolUse";
            metadata.insert("is_failure".into(), json!(!succeeded));
            let normalized = normalize_tool_outcome(
                &data,
                Some(succeeded),
                Some(&format!("claude.hook:{name}")),
            );
            normalized.writes.apply(&mut data);
        }
        let native = json!({"_platform_session_id": delivery.platform_session_id, "_enqueued_at": delivery.enqueued_at});
        copy_platform_session_metadata(&native, &mut metadata);
        let now = OffsetDateTime::now_utc();
        let chrono_now = chrono::DateTime::from_timestamp(now.unix_timestamp(), now.nanosecond())
            .expect("current timestamp is representable")
            .fixed_offset();
        let timestamp = hook_event_timestamp(&native, chrono_now);
        let nanos = i128::from(timestamp.timestamp()) * 1_000_000_000
            + i128::from(timestamp.timestamp_subsec_nanos());
        let timestamp = OffsetDateTime::from_unix_timestamp_nanos(nanos)?.to_offset(
            UtcOffset::from_whole_seconds(timestamp.offset().local_minus_utc())?,
        );
        let mut event = HookEvent {
            event_type,
            session_id,
            source: SessionSource::Claude,
            timestamp,
            data,
            machine_id: text("machine_id"),
            cwd: text("cwd"),
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata,
            lifecycle: Default::default(),
        };
        correlate_hook_lifecycle(&mut event);
        match name {
            "Stop" => event.lifecycle.turn_disposition = TurnDisposition::Completed,
            "StopFailure" => event.lifecycle.turn_disposition = TurnDisposition::EndedNonUser,
            "PermissionRequest" => {
                event.lifecycle.wait_kind = Some(
                    if event.data.get("tool_name").and_then(Value::as_str)
                        == Some("AskUserQuestion")
                    {
                        WaitKind::Input
                    } else {
                        WaitKind::Approval
                    },
                )
            }
            "PermissionDenied" => {
                event.lifecycle.wait_kind = Some(WaitKind::Approval);
                event.lifecycle.wait_resolution = Some(WaitResolution::Abandoned);
            }
            "Elicitation" => event.lifecycle.wait_kind = Some(WaitKind::Input),
            "ElicitationResult" => {
                event.lifecycle.wait_kind = Some(WaitKind::Input);
                event.lifecycle.wait_resolution = Some(WaitResolution::Ambiguous);
            }
            "Notification"
                if event
                    .lifecycle
                    .wait_token
                    .as_deref()
                    .is_some_and(|token| !token.is_empty()) =>
            {
                if let Some(kind) = event
                    .data
                    .get("notification_type")
                    .or_else(|| event.data.get("type"))
                    .and_then(Value::as_str)
                {
                    event.lifecycle.wait_kind = match kind.to_lowercase().as_str() {
                        "ask_user_question" | "elicitation" | "elicitation_dialog" => {
                            Some(WaitKind::Input)
                        }
                        "permission_prompt" | "permission_request" | "plan_approval" => {
                            Some(WaitKind::Approval)
                        }
                        _ => None,
                    };
                }
            }
            _ => {}
        }
        Ok(Some(event))
    }

    fn translate_from_hook_response(
        &self,
        response: HookResponse,
    ) -> Result<Map<String, Value>, Self::Error> {
        self.render_with_context(
            response,
            None,
            super::context_delivery::ADDITIONAL_CONTEXT_LIMIT,
            |_| Ok(()),
        )
    }
}
