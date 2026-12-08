//! Invocation-bound Codex hook adapter.

use std::{cell::RefCell, error::Error, io};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{
    HookDecision, HookEvent, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitKind,
    correlate_hook_lifecycle,
};
use gobby_workflows::normalize::{ShellError, normalize_tool_fields};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};

use super::capabilities::{ContextChannel, provider_capabilities};
use super::degradation::{ContextEffect, ContextPiece, page_context};
use super::{
    Adapter, AdapterKind, SessionMetadataOptions, copy_platform_session_metadata,
    hook_event_timestamp, normalize_adapter_response_reason, session_metadata_lines,
    system_message_has_session_banner,
};
use crate::envelope::AdapterDelivery;

pub type CodexAdapterError = Box<dyn Error + Send + Sync>;

/// Caller-owned observations bound to the admitted session. Hook payload paths
/// are not trusted file locations. Missing observations confer no authority.
pub trait CodexObservations {
    fn observed_reasoning_effort(&self, data: &Map<String, Value>) -> Option<String>;
    fn pending_shell_call(&self, data: &Map<String, Value>, command: &str) -> Option<PendingShell>;
    fn command_execution_result(&self, data: &Map<String, Value>)
    -> Option<CommandExecutionResult>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingShell {
    Proven {
        workdir: String,
        outer_call_id: Option<String>,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExecutionResult {
    pub command: String,
    pub cwd: Option<String>,
    pub exit_code: i64,
    pub success: bool,
    pub output: String,
}

#[derive(Debug)]
struct CodexNormalizationError(ShellError);

impl std::fmt::Display for CodexNormalizationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:?}", self.0)
    }
}

impl Error for CodexNormalizationError {}

pub struct CodexAdapter<'a, 'checkout, B: NodeCheckoutBackend> {
    hook_type: &'a str,
    scope: EpochScope,
    checkout: RefCell<&'a mut CheckoutReads<'checkout, B>>,
    observations: &'a dyn CodexObservations,
}

impl<'a, 'checkout, B: NodeCheckoutBackend> CodexAdapter<'a, 'checkout, B> {
    pub fn new(
        hook_type: &'a str,
        scope: EpochScope,
        checkout: &'a mut CheckoutReads<'checkout, B>,
        observations: &'a dyn CodexObservations,
    ) -> Self {
        Self {
            hook_type,
            scope,
            checkout: RefCell::new(checkout),
            observations,
        }
    }

    pub fn render_with_context(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        limit: usize,
        effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, CodexAdapterError> {
        let name = self.hook_type;
        let Some(capability) =
            provider_capabilities("codex").and_then(|source| source.get_hook(name))
        else {
            return Ok(Map::new());
        };
        if name == "Interrupt" {
            return Ok(response
                .system_message
                .filter(|message| !message.is_empty())
                .map_or_else(Map::new, |message| {
                    Map::from_iter([("systemMessage".into(), json!(message))])
                }));
        }
        let channel = capability.context_channel;
        let denied = matches!(response.decision, HookDecision::Deny | HookDecision::Block);
        let reason = normalize_adapter_response_reason(
            response.decision.as_str(),
            response.reason.as_deref(),
            "codex",
            Some(name),
            |_| {},
        );
        let mut output = Map::from_iter([("continue".into(), json!(true))]);
        let mut hook_output = Map::new();
        let permission = response
            .permission_decision
            .map(|decision| match decision {
                PermissionDecision::Allow => "allow",
                PermissionDecision::Deny => "deny",
            })
            .or(response.auto_approve.then_some("allow"));
        if name == "PreToolUse" && denied {
            output.remove("continue");
            output.insert("decision".into(), json!("block"));
            hook_output.insert("permissionDecision".into(), json!("deny"));
            if let Some(reason) = reason {
                output.insert("reason".into(), json!(reason));
                hook_output.insert("permissionDecisionReason".into(), json!(reason));
            }
        } else if name == "PreToolUse" {
            let permission = permission.or(response.modified_input.as_ref().map(|_| "allow"));
            if let Some(permission) = permission {
                hook_output.insert("permissionDecision".into(), json!(permission));
                if permission == "allow"
                    && let Some(input) = &response.modified_input
                {
                    hook_output.insert("updatedInput".into(), json!(input));
                }
            }
        } else if name == "PermissionRequest" {
            if denied {
                let mut decision = Map::from_iter([("behavior".into(), json!("deny"))]);
                if let Some(reason) = reason {
                    decision.insert("message".into(), json!(reason));
                }
                hook_output.insert("decision".into(), json!(decision));
            } else if let Some(permission) = permission {
                hook_output.insert("decision".into(), json!({"behavior": permission}));
            }
        } else if denied
            && !matches!(
                name,
                "SubagentStart" | "PreCompact" | "PostCompact" | "PostToolUse" | "SubagentStop"
            )
        {
            output.insert("continue".into(), json!(false));
            output.insert("decision".into(), json!("block"));
            if let Some(reason) = reason {
                output.insert("reason".into(), json!(reason));
            }
            return Ok(output);
        }

        let mut parts = Vec::new();
        if let Some(message) = response
            .system_message
            .as_ref()
            .filter(|message| !message.is_empty())
        {
            if channel == ContextChannel::SystemMessage {
                output.insert("systemMessage".into(), json!(message));
            } else {
                parts.push(("system_message".into(), message.clone()));
            }
        }
        if response
            .metadata
            .get("session_id")
            .is_some_and(crate::envelope::truthy)
        {
            let metadata = session_metadata_lines(
                &Value::Object(response.metadata.clone()),
                SessionMetadataOptions {
                    session_id: !(matches!(name, "SessionStart" | "SubagentStart")
                        && system_message_has_session_banner(response.system_message.as_deref())),
                    tty: false,
                    ..SessionMetadataOptions::default()
                },
            );
            if !metadata.is_empty() {
                parts.push(("metadata".into(), metadata.join("\n")));
            }
        }
        parts.extend(response.context_contributors());
        let context = page_context(&parts, pending, limit, effect)?;
        if !context.is_empty() {
            match channel {
                ContextChannel::AdditionalContext => {
                    hook_output.insert("additionalContext".into(), json!(context));
                }
                ContextChannel::SystemMessage => {
                    let combined = output
                        .get("systemMessage")
                        .and_then(Value::as_str)
                        .map_or_else(
                            || context.clone(),
                            |message| format!("{message}\n\n{context}"),
                        );
                    output.insert("systemMessage".into(), json!(combined));
                }
                _ => {}
            }
        }
        if !hook_output.is_empty() {
            hook_output.insert("hookEventName".into(), json!(name));
            output.insert("hookSpecificOutput".into(), json!(hook_output));
        }
        Ok(output)
    }
}

impl<B: NodeCheckoutBackend> Adapter for CodexAdapter<'_, '_, B> {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = CodexAdapterError;

    fn kind(&self) -> AdapterKind {
        AdapterKind::CodexHooks
    }

    fn translate_to_hook_event(
        &self,
        delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<HookEvent>, Self::Error> {
        let Some(capability) =
            provider_capabilities("codex").and_then(|source| source.get_hook(delivery.hook_type))
        else {
            return Ok(None);
        };
        let Some(event_type) = HookEventType::from_wire(capability.event_type) else {
            return Ok(None);
        };
        let raw = delivery.input_data.as_object().cloned().unwrap_or_default();
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
        let mut data = raw.clone();
        if self.checkout.borrow().node_origin() != matches!(self.scope, EpochScope::Remote(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkout origin does not match admitted delivery",
            )
            .into());
        }
        {
            let mut checkout = self.checkout.borrow_mut();
            normalize_tool_fields(&mut **checkout, &mut data, true)
                .map_err(CodexNormalizationError)?;
        }
        if let Some(effort) = self.observations.observed_reasoning_effort(&data) {
            data.insert("effort".into(), json!(effort));
        } else {
            data.remove("effort");
        }
        let mut metadata =
            Map::from_iter([("_native_hook_type".into(), json!(delivery.hook_type))]);
        if raw.get("is_error").is_some_and(crate::envelope::truthy) {
            metadata.insert("is_failure".into(), json!(true));
        }
        if let Some(input) = data.get("tool_input").filter(|input| input.is_object()) {
            metadata.insert("raw_tool_input".into(), input.clone());
        }
        if let Some(original) = data.remove("_original_tool_name") {
            metadata.insert("original_tool_name".into(), original);
            if let Some(name) = data.get("tool_name") {
                metadata.insert("normalized_tool_name".into(), name.clone());
            }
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
            session_id: text("session_id").unwrap_or_default(),
            source: SessionSource::Codex,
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
        match delivery.hook_type {
            "Stop" => event.lifecycle.turn_disposition = TurnDisposition::Completed,
            "Interrupt" => event.lifecycle.turn_disposition = TurnDisposition::UserInterrupted,
            "PermissionRequest" if event.lifecycle.wait_token.is_some() => {
                event.lifecycle.wait_kind = Some(WaitKind::Approval);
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
