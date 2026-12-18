//! Dormant WebSocket hook response observer.

use chrono::{SecondsFormat, Utc};
use gobby_core::{
    family::FramePublisher, route_family::BoxFut, tool_outcomes::hook_event_tool_outcome,
};
use gobby_ingress::{
    adapters::hook_types::{HookType, project_payload},
    pipeline::{DispatchError, ordering::ResponseObservers},
    seams::HandlerError,
};
use gobby_sessions::transcripts::parser::observed_reasoning_effort;
use gobby_workflows::{
    definitions::{ElicitationAction, PermissionDecision},
    event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse},
    normalize::normalize_notification_input,
};
use serde_json::{Map, Value, json};

use crate::websocket::broker::HookEventPublisher;

/// Settings supplied by the current configuration epoch.
#[derive(Debug)]
pub struct HookBroadcastSettings {
    pub enabled: bool,
    pub broadcast_events: Vec<String>,
    pub include_payload: bool,
}

impl Default for HookBroadcastSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            broadcast_events: [
                "session-start",
                "session-end",
                "interrupt",
                "pre-tool-use",
                "post-tool-use",
            ]
            .map(str::to_owned)
            .into(),
            include_payload: true,
        }
    }
}

/// Publish hook frames and forward enrichment to the existing observer.
pub struct NativeResponseObservers<'a> {
    enricher: &'a dyn ResponseObservers,
    publisher: &'a dyn FramePublisher,
    settings: Option<&'a HookBroadcastSettings>,
}

impl<'a> NativeResponseObservers<'a> {
    pub fn new(
        enricher: &'a dyn ResponseObservers,
        publisher: &'a HookEventPublisher<'_>,
        settings: Option<&'a HookBroadcastSettings>,
    ) -> Self {
        Self {
            enricher,
            publisher,
            settings,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_publisher(
        enricher: &'a dyn ResponseObservers,
        publisher: &'a dyn FramePublisher,
        settings: &'a HookBroadcastSettings,
    ) -> Self {
        Self {
            enricher,
            publisher,
            settings: Some(settings),
        }
    }
}

impl ResponseObservers for NativeResponseObservers<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.enricher.enrich(event, response, workflow_context)
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let Some(settings) = self.settings.filter(|settings| settings.enabled) else {
                return Ok(());
            };
            let Some(kind) = hook_type(event) else {
                return Ok(());
            };
            if !settings
                .broadcast_events
                .iter()
                .any(|selected| selected == kind.as_str())
            {
                return Ok(());
            }
            let Some(frame) = broadcast_frame(kind, event, response, settings.include_payload)
            else {
                tracing::warn!(
                    hook_type = kind.as_str(),
                    "hook broadcast payload did not validate"
                );
                return Ok(());
            };
            self.publisher
                .publish_frames(&frame, vec![frame.to_string()])
                .map_err(|_| {
                    DispatchError::Handler(HandlerError::Handler {
                        message: "hook broadcast publisher refused the frame".into(),
                    })
                })
        })
    }
}

fn hook_type(event: &HookEvent) -> Option<HookType> {
    match event.event_type {
        HookEventType::BeforeAgent => Some(HookType::UserPromptSubmit),
        HookEventType::AfterAgent => Some(HookType::Stop),
        HookEventType::BeforeTool | HookEventType::BeforeToolSelection => {
            Some(HookType::PreToolUse)
        }
        HookEventType::AfterTool => {
            let outcome = hook_event_tool_outcome(
                &Value::Object(event.data.clone()),
                &Value::Object(event.metadata.clone()),
            );
            Some(if outcome.succeeded() == Some(false) {
                HookType::PostToolUseFailure
            } else {
                HookType::PostToolUse
            })
        }
        event_type => event_type.as_str().replace('_', "-").parse().ok(),
    }
}

fn broadcast_frame(
    kind: HookType,
    event: &HookEvent,
    response: &HookResponse,
    include_payload: bool,
) -> Option<Value> {
    let mut input = project_payload(
        "input",
        kind.as_str(),
        &Value::Object(normalized_input(kind, event, response)),
    )?;
    let mut result = project_payload("output", kind.as_str(), &output(kind, response))?;
    let input_fields = input.as_object_mut()?;
    input_fields.retain(|_, value| !value.is_null());
    result.as_object_mut()?.retain(|_, value| !value.is_null());

    let timestamp = Utc::now();
    let precision = if timestamp.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    let mut frame = Map::from_iter([
        ("type".into(), json!("hook_event")),
        ("event_type".into(), json!(kind.as_str())),
        (
            "timestamp".into(),
            json!(timestamp.to_rfc3339_opts(precision, false)),
        ),
    ]);
    if let Some(task_id) = input_fields
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        frame.insert("task_id".into(), json!(task_id));
        if let Some(context) = input_fields
            .get("metadata")
            .and_then(|metadata| metadata.get("_task_context"))
        {
            frame.insert("task_context".into(), context.clone());
        }
    }
    if include_payload {
        if let Some(session_id) = input_fields
            .get("external_id")
            .or_else(|| input_fields.get("session_id"))
        {
            frame.insert("session_id".into(), session_id.clone());
        }
        frame.insert("data".into(), input);
        frame.insert("result".into(), result);
    }
    Some(Value::Object(frame))
}

fn normalized_input(
    kind: HookType,
    event: &HookEvent,
    response: &HookResponse,
) -> Map<String, Value> {
    let mut input = event.data.clone();
    if let Some(effort) = observed_reasoning_effort(&input) {
        input.insert("effort".into(), json!(effort));
    } else {
        input.remove("effort");
    }
    let external_id = [
        nonempty(input.get("external_id")),
        Some(event.session_id.as_str()).filter(|text| !text.trim().is_empty()),
        nonempty(input.get("sessionId")),
        nonempty(input.get("session_id")),
        nonempty(event.metadata.get("_external_id")),
        nonempty(event.metadata.get("_platform_session_id")),
    ]
    .into_iter()
    .flatten()
    .next();
    if let Some(external_id) = external_id {
        input.insert("external_id".into(), json!(external_id));
    }
    match kind {
        HookType::SubagentStart | HookType::SubagentStop => {
            if let Some(external_id) = input.get("external_id").cloned() {
                input.entry("subagent_id").or_insert(external_id);
            }
        }
        HookType::UserPromptSubmit => {
            if let Some(prompt) = input.get("prompt").cloned() {
                input.entry("prompt_text").or_insert(prompt);
            }
        }
        HookType::PermissionRequest => {
            input.entry("tool_name").or_insert(json!("unknown"));
            input.entry("tool_input").or_insert(json!({}));
        }
        HookType::PreToolUse if event.event_type == HookEventType::BeforeToolSelection => {
            input
                .entry("tool_name")
                .or_insert(json!("(tool_selection)"));
        }
        HookType::PostToolUse | HookType::PostToolUseFailure => {
            normalize_post_tool_input(&mut input, response, kind == HookType::PostToolUseFailure);
        }
        HookType::Notification => normalize_notification_input(&mut input),
        _ => {}
    }
    input
}

fn nonempty(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn normalize_post_tool_input(
    input: &mut Map<String, Value>,
    response: &HookResponse,
    failed: bool,
) {
    const ALIASES: [&str; 4] = ["toolName", "tool", "name", "function_name"];
    const RESULTS: [&str; 5] = [
        "tool_output",
        "tool_response",
        "tool_result",
        "output",
        "result",
    ];
    if nonempty(input.get("tool_name")).is_none()
        && let Some(name) = ALIASES
            .iter()
            .find_map(|key| nonempty(input.get(*key)))
            .or_else(|| {
                ALIASES.iter().find_map(|key| {
                    nonempty(input.get("tool_input").and_then(|tool| tool.get(*key)))
                })
            })
            .or_else(|| nonempty(response.metadata.get("_normalized_tool_name")))
    {
        input.insert("tool_name".into(), json!(name));
    }
    if failed && nonempty(input.get("error")).is_none() {
        let message = RESULTS
            .iter()
            .find_map(|key| nonempty(input.get(*key).and_then(|value| value.get("error"))))
            .or_else(|| RESULTS.iter().find_map(|key| nonempty(input.get(*key))))
            .map(str::to_owned)
            .or_else(|| match input.get("error") {
                Some(Value::Bool(true)) => Some("True".into()),
                Some(Value::Number(number)) if number.as_f64() != Some(0.0) => {
                    Some(number.to_string())
                }
                Some(value @ Value::Array(items)) if !items.is_empty() => Some(value.to_string()),
                Some(value @ Value::Object(fields)) if !fields.is_empty() => {
                    Some(value.to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| "Tool execution failed.".into());
        input.insert("error".into(), json!(message));
    }
}

fn output(kind: HookType, response: &HookResponse) -> Value {
    let denies = matches!(response.decision, HookDecision::Deny | HookDecision::Block);
    let modified_input = response
        .modified_input
        .as_ref()
        .filter(|fields| !fields.is_empty());
    let updated_permissions = response
        .updated_permissions
        .as_ref()
        .filter(|entries| !entries.is_empty());
    let mut fields = Map::from_iter([
        ("continue".into(), json!(!denies)),
        ("decision".into(), json!(response.decision.as_str())),
        ("stopReason".into(), json!(response.reason)),
        ("systemMessage".into(), json!(response.system_message)),
        ("displayContent".into(), json!(response.display_content)),
        (
            "additionalContext".into(),
            json!(response.context.as_deref().filter(|text| !text.is_empty())),
        ),
        ("updatedInput".into(), json!(modified_input)),
        ("watchPaths".into(), json!(response.watch_paths)),
        (
            "worktreePath".into(),
            json!(
                response
                    .worktree_path
                    .as_deref()
                    .filter(|path| !path.is_empty())
            ),
        ),
        ("content".into(), json!(response.elicitation_content)),
        ("errorMessage".into(), json!(response.elicitation_error)),
    ]);
    if response.retry {
        fields.insert("retry".into(), json!(true));
    }
    if let Some(action) = response.elicitation_action {
        let action = match action {
            ElicitationAction::Accept => "accept",
            ElicitationAction::Decline => "decline",
            ElicitationAction::Cancel => "cancel",
        };
        fields.insert("action".into(), json!(action));
    }
    match kind {
        HookType::PreToolUse => {
            let decision = if response.auto_approve {
                Some("allow")
            } else if denies {
                Some("deny")
            } else if response.decision == HookDecision::Ask {
                Some("ask")
            } else {
                None
            };
            if let Some(decision) = decision {
                fields.insert("permissionDecision".into(), json!(decision));
                if let Some(reason) = response
                    .reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())
                {
                    fields.insert("permissionDecisionReason".into(), json!(reason));
                }
            }
        }
        HookType::PermissionRequest => {
            let behavior = response.permission_decision.or_else(|| {
                if denies {
                    Some(PermissionDecision::Deny)
                } else if response.decision == HookDecision::Allow
                    || modified_input.is_some()
                    || updated_permissions.is_some()
                {
                    Some(PermissionDecision::Allow)
                } else {
                    None
                }
            });
            if let Some(behavior) = behavior {
                let mut decision = match behavior {
                    PermissionDecision::Allow => Map::from_iter([
                        ("behavior".into(), json!("allow")),
                        ("updatedInput".into(), json!(modified_input)),
                        ("updatedPermissions".into(), json!(updated_permissions)),
                    ]),
                    PermissionDecision::Deny => Map::from_iter([
                        ("behavior".into(), json!("deny")),
                        (
                            "message".into(),
                            json!(
                                response
                                    .reason
                                    .as_deref()
                                    .filter(|reason| !reason.is_empty())
                            ),
                        ),
                    ]),
                };
                decision.retain(|_, value| !value.is_null());
                fields.insert("decision".into(), Value::Object(decision));
            }
        }
        _ => {}
    }
    fields.retain(|_, value| !value.is_null());
    Value::Object(fields)
}

#[cfg(test)]
mod tests;
