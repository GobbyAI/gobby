//! Invocation-bound Codex hook adapter.

pub mod lifecycle;
pub mod shared;

use std::{cell::RefCell, error::Error, io, path::Path};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::normalize_tool_outcome;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use gobby_workflows::normalize::{
    ShellError, current_tool_cwd, is_shell_tool, literal_shell_workdir, normalize_tool_fields,
};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};

use super::capabilities::{ContextChannel, provider_capabilities};
use super::degradation::{
    AdapterDegradation, ContextEffect, ContextPiece, page_context, present_response_fields,
    record_unsupported_response_fields,
};
use super::{
    Adapter, AdapterKind, SessionMetadataOptions, copy_platform_session_metadata,
    hook_event_timestamp, normalize_adapter_response_reason, session_metadata_lines,
    system_message_has_session_banner,
};
use crate::envelope::AdapterDelivery;

type DegradationRecorder<'a> = dyn for<'event> Fn(AdapterDegradation<'event>) + 'a;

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

#[derive(Default)]
struct ShellEvidence {
    unproven: bool,
    replaced_input: bool,
    outer_call_id: Option<String>,
    refusal: Option<String>,
}

#[derive(Debug)]
struct CodexNormalizationError(ShellError);

impl std::fmt::Display for CodexNormalizationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:?}", self.0)
    }
}

impl Error for CodexNormalizationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

pub struct CodexAdapter<'a, 'checkout, B: NodeCheckoutBackend> {
    hook_type: &'a str,
    scope: EpochScope,
    checkout: RefCell<&'a mut CheckoutReads<'checkout, B>>,
    observations: &'a dyn CodexObservations,
    degradation_recorder: &'a DegradationRecorder<'a>,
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
            degradation_recorder: &|_| {},
        }
    }

    pub fn with_degradation_recorder(mut self, recorder: &'a DegradationRecorder<'a>) -> Self {
        self.degradation_recorder = recorder;
        self
    }

    /// Shell observations are admitted by the caller, never by a path in a hook.
    fn pre_tool_evidence(&self, data: &mut Map<String, Value>) -> ShellEvidence {
        let Some(input) = data.get("tool_input").and_then(Value::as_object) else {
            return ShellEvidence {
                unproven: true,
                ..Default::default()
            };
        };
        let command = input
            .get("command")
            .or_else(|| input.get("cmd"))
            .and_then(Value::as_str);
        let explicit = ["workdir", "cwd"].iter().find_map(|key| {
            input
                .get(*key)
                .filter(|value| crate::envelope::truthy(value))
        });
        let remote = matches!(self.scope, EpochScope::Remote(_));

        if let Some(explicit) = explicit {
            if explicit
                .as_str()
                .is_none_or(|value| value.trim().is_empty())
            {
                return ShellEvidence {
                    unproven: true,
                    ..Default::default()
                };
            }
            let Ok(Some(cwd)) = current_tool_cwd(&mut **self.checkout.borrow_mut(), data) else {
                return ShellEvidence {
                    unproven: true,
                    ..Default::default()
                };
            };
            let outer_call_id = if remote {
                None
            } else {
                command.and_then(|command| {
                    match self
                        .observations
                        .pending_shell_call(&observation_data(data), command)
                    {
                        Some(PendingShell::Proven {
                            workdir,
                            outer_call_id,
                        }) if Path::new(&workdir) == cwd => outer_call_id,
                        _ => None,
                    }
                })
            };
            return ShellEvidence {
                outer_call_id,
                ..Default::default()
            };
        }

        let observation = if remote {
            command
                .and_then(literal_shell_workdir)
                .map(|workdir| PendingShell::Proven {
                    workdir,
                    outer_call_id: None,
                })
        } else {
            command.and_then(|command| {
                self.observations
                    .pending_shell_call(&observation_data(data), command)
            })
        };
        match observation {
            Some(PendingShell::Proven {
                workdir,
                outer_call_id,
            }) if Path::new(&workdir).is_absolute() => {
                let mut input = input.clone();
                input.insert("workdir".into(), json!(workdir));
                data.insert("tool_input".into(), Value::Object(input));
                ShellEvidence {
                    replaced_input: true,
                    outer_call_id,
                    ..Default::default()
                }
            }
            Some(PendingShell::Refused { reason }) => ShellEvidence {
                unproven: true,
                refusal: Some(reason),
                ..Default::default()
            },
            _ => ShellEvidence {
                unproven: true,
                ..Default::default()
            },
        }
    }

    fn post_tool_evidence(&self, data: &mut Map<String, Value>) -> bool {
        if self.scope != EpochScope::Local {
            return false;
        }
        let Some(result) = self
            .observations
            .command_execution_result(&observation_data(data))
        else {
            return false;
        };
        if result.success != (result.exit_code == 0) {
            return false;
        }
        let mut input = data
            .get("tool_input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        input.insert("command".into(), json!(result.command));
        if let Some(cwd) = &result.cwd {
            input.insert("workdir".into(), json!(cwd));
        }
        data.insert("tool_input".into(), Value::Object(input));
        data.insert("tool_result".into(), json!({"command": result.command, "cwd": result.cwd, "exit_code": result.exit_code, "success": result.success, "output": result.output, "outcome_provenance": "codex.event_msg.command_execution"}));
        normalize_tool_outcome(
            data,
            Some(result.success),
            Some("codex.event_msg.command_execution"),
        )
        .writes
        .apply(data);
        data.insert("_tool_outcome_locked".into(), json!(true));
        true
    }

    pub fn render_with_context(
        &self,
        response: HookResponse,
        pending: Option<Vec<ContextPiece>>,
        limit: usize,
        effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, CodexAdapterError> {
        let name = self.hook_type;
        record_unsupported_response_fields(
            &present_response_fields(&response),
            "codex",
            Some(name),
            self.degradation_recorder,
        );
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
        let context = if matches!(
            channel,
            ContextChannel::AdditionalContext | ContextChannel::SystemMessage
        ) {
            parts.extend(response.context_contributors());
            page_context(&parts, pending, limit, effect)?
        } else {
            String::new()
        };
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

fn observation_data(data: &Map<String, Value>) -> Map<String, Value> {
    let mut observation = data.clone();
    observation.remove("transcript_path");
    observation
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
        // Authority markers belong to the normalization pipeline, not native input.
        data.remove("_tool_outcome_locked");
        data.remove("_tool_outcome_trust");
        if self.checkout.borrow().node_origin() != matches!(self.scope, EpochScope::Remote(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkout origin does not match admitted delivery",
            )
            .into());
        }
        let shell = raw
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(is_shell_tool);
        let mut evidence = ShellEvidence::default();
        if shell && delivery.hook_type == "PreToolUse" {
            evidence = self.pre_tool_evidence(&mut data);
        } else if shell && delivery.hook_type == "PostToolUse" {
            evidence.replaced_input = self.post_tool_evidence(&mut data);
        }
        {
            let mut checkout = self.checkout.borrow_mut();
            normalize_tool_fields(&mut **checkout, &mut data, true)
                .map_err(CodexNormalizationError)?;
        }
        if let Some(effort) = self
            .observations
            .observed_reasoning_effort(&observation_data(&data))
        {
            data.insert("effort".into(), json!(effort));
        } else {
            data.remove("effort");
        }
        if let Some((alias, canonical)) = data
            .get("tool_name")
            .and_then(Value::as_str)
            .and_then(|name| shared::TOOL_MAP.iter().find(|(alias, _)| *alias == name))
        {
            data.entry("_original_tool_name")
                .or_insert_with(|| json!(alias));
            data.insert("tool_name".into(), json!(canonical));
        }
        let mut metadata =
            Map::from_iter([("_native_hook_type".into(), json!(delivery.hook_type))]);
        if let Some(outer_call_id) = evidence.outer_call_id {
            metadata.insert("_native_shell_outer_call_id".into(), json!(outer_call_id));
        }
        if let Some(refusal) = evidence.refusal {
            metadata.insert("_native_shell_cwd_refusal".into(), json!(refusal));
        }
        if evidence.unproven {
            let mut input = raw
                .get("tool_input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            input.remove("workdir");
            input.remove("cwd");
            let mut unscoped = Map::from_iter([
                ("tool_name".into(), json!("Bash")),
                ("tool_input".into(), Value::Object(input)),
                ("cwd".into(), Value::Null),
            ]);
            normalize_tool_fields(&mut **self.checkout.borrow_mut(), &mut unscoped, false)
                .map_err(CodexNormalizationError)?;
            metadata.insert("_native_shell_cwd_unproven".into(), json!(true));
            metadata.insert(
                "_native_shell_read_only".into(),
                json!(unscoped.get("canonical_read_only") == Some(&Value::Bool(true))),
            );
        }
        if data.get("is_error").is_some_and(crate::envelope::truthy) {
            metadata.insert("is_failure".into(), json!(true));
        }
        let original_input = if evidence.replaced_input {
            raw.get("tool_input")
        } else {
            data.get("tool_input")
        };
        if let Some(input) = original_input.filter(|input| input.is_object()) {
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
        lifecycle::annotate_codex_hook_event(&mut event, delivery.hook_type);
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
