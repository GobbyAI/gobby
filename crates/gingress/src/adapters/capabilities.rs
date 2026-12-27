//! Native hook capabilities. Capability aliases are independent of HTTP adapter selection.

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::envelope::nonempty_string;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContextChannel {
    None,
    AdditionalContext,
    SystemMessage,
    InjectSteps,
}

impl ContextChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::AdditionalContext => "additionalContext",
            Self::SystemMessage => "systemMessage",
            Self::InjectSteps => "injectSteps",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionStyle {
    None,
    TopLevelBlock,
    PreToolUse,
    PermissionRequest,
    PermissionDenied,
    HardStop,
    WatchPaths,
    WorktreeCreate,
    Elicitation,
    ElicitationResult,
    CompactStop,
    ModelRequest,
    ToolSelection,
    IgnoreBlock,
    DisplayContent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonFormat {
    Passthrough,
}

pub const RESPONSE_FIELD_NAMES: &[&str] = &[
    "auto_approve",
    "context",
    "decision",
    "display_content",
    "elicitation_action",
    "elicitation_content",
    "elicitation_error",
    "metadata",
    "modified_input",
    "modify_args",
    "permission_decision",
    "reason",
    "retry",
    "system_message",
    "trigger_action",
    "updated_permissions",
    "watch_paths",
    "worktree_path",
];
pub const BASE_SUPPORTED_RESPONSE_FIELDS: &[&str] =
    &["decision", "metadata", "reason", "system_message"];
pub const GROK_MODEL_REASON_WINDOW_CHARS: usize = 256;

#[derive(Clone, Copy, Debug)]
pub struct HookCapability {
    pub hook_name: &'static str,
    pub event_type: &'static str,
    pub context_channel: ContextChannel,
    pub decision_style: ProviderDecisionStyle,
    pub reason_format: ReasonFormat,
    pub starts_session: bool,
    extra_response_fields: &'static [&'static str],
    before_model_mailbox: bool,
}

impl HookCapability {
    pub fn supports_response_field(&self, field: &str) -> bool {
        BASE_SUPPORTED_RESPONSE_FIELDS.contains(&field)
            || self.extra_response_fields.contains(&field)
    }

    pub fn unsupported_response_fields(&self) -> impl Iterator<Item = &'static str> + '_ {
        RESPONSE_FIELD_NAMES
            .iter()
            .copied()
            .filter(|field| !self.supports_response_field(field))
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(untagged)]
pub enum TransportCapability {
    Flag(bool),
    Commands(&'static [&'static str]),
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderCapabilities {
    pub source: &'static str,
    pub hook_events: &'static [HookCapability],
    pub hook_aliases: &'static [(&'static str, &'static str)],
    pub supports_elicitation: bool,
    pub supports_permission_neutral_rewrite: bool,
    pub supports_permissions: bool,
    pub transport_capabilities: &'static [(&'static str, TransportCapability)],
}

impl ProviderCapabilities {
    pub fn get_hook(&self, hook_type: &str) -> Option<&HookCapability> {
        self.hook_events
            .iter()
            .find(|hook| hook.hook_name == hook_type)
            .or_else(|| {
                let (_, canonical) = self
                    .hook_aliases
                    .iter()
                    .find(|(alias, _)| *alias == hook_type)?;
                self.hook_events
                    .iter()
                    .find(|hook| hook.hook_name == *canonical)
            })
    }

    pub fn context_channel_for(&self, hook_type: &str) -> ContextChannel {
        self.get_hook(hook_type)
            .map_or(ContextChannel::None, |hook| hook.context_channel)
    }
}

pub fn capability_profile(source: &str) -> Option<Value> {
    let provider = provider_capabilities(source)?;
    let hook_events: Map<String, Value> = provider
        .hook_events
        .iter()
        .map(|hook| {
            let supported: Vec<_> = RESPONSE_FIELD_NAMES
                .iter()
                .copied()
                .filter(|field| hook.supports_response_field(field))
                .collect();
            (
                hook.hook_name.to_owned(),
                json!({
                    "hook_name": hook.hook_name, "event_type": hook.event_type,
                    "context_channel": hook.context_channel, "decision_style": hook.decision_style,
                    "reason_format": hook.reason_format, "starts_session": hook.starts_session,
                    "supported_response_fields": supported,
                }),
            )
        })
        .collect();
    let hook_aliases: Map<String, Value> = provider
        .hook_aliases
        .iter()
        .map(|&(alias, hook)| (alias.to_owned(), json!(hook)))
        .collect();
    let transport: Map<String, Value> = provider
        .transport_capabilities
        .iter()
        .map(|&(name, capability)| (name.to_owned(), json!(capability)))
        .collect();
    Some(json!({
        "source": provider.source, "hook_events": hook_events, "hook_aliases": hook_aliases,
        "supports_elicitation": provider.supports_elicitation,
        "supports_permission_neutral_rewrite": provider.supports_permission_neutral_rewrite,
        "supports_permissions": provider.supports_permissions,
        "transport_capabilities": transport,
    }))
}

pub fn provider_capabilities(source: &str) -> Option<&'static ProviderCapabilities> {
    Some(match source {
        "agy" => &AGY,
        "claude" | "claude_code" => &CLAUDE,
        "codex" => &CODEX,
        "droid" => &DROID,
        "grok" => &GROK,
        "unknown" => &UNKNOWN,
        _ => return None,
    })
}

/// The event type a log line may name for an envelope's hook. It comes from the source's own table,
/// so no text of the envelope reaches the log.
pub fn logged_event_type(source: &str, hook_type: &str) -> &'static str {
    provider_capabilities(source)
        .and_then(|provider| provider.get_hook(hook_type))
        .map_or("unlisted", |hook| hook.event_type)
}

/// The event types a tool decision delivers (Python's `TOOL_DECISION_EVENTS`).
const TOOL_DECISION_EVENTS: [&str; 2] = ["before_tool", "permission_request"];

/// Whether `hook_type` from `source` is a tool decision (Python's `is_tool_decision`).
pub fn is_tool_decision(source: &str, hook_type: &str) -> bool {
    provider_capabilities(source)
        .and_then(|capabilities| capabilities.get_hook(hook_type))
        .is_some_and(|hook| TOOL_DECISION_EVENTS.contains(&hook.event_type))
}

pub fn hook_supports_model_context(source: &str, event_type: &str, metadata: &Value) -> bool {
    let Some(provider) = provider_capabilities(source) else {
        return false;
    };
    let Some(hook) =
        nonempty_string(metadata.get("_native_hook_type")).and_then(|name| provider.get_hook(name))
    else {
        return false;
    };
    hook.event_type == event_type
        && if provider.source == "codex" {
            hook.context_channel == ContextChannel::AdditionalContext
        } else {
            hook.context_channel != ContextChannel::None
        }
}

/// Some native hooks translate to BeforeModel after the first invocation of a turn.
pub fn hook_allows_before_model_mailbox(source: &str, native_hook: Option<&Value>) -> bool {
    let Some(name) = nonempty_string(native_hook) else {
        return false;
    };
    provider_capabilities(source)
        .and_then(|provider| provider.get_hook(name))
        .is_some_and(|hook| hook.hook_name == name && hook.before_model_mailbox)
}

pub fn present_unsupported_response_fields(
    response: &Value,
    hook: Option<(&str, &str)>,
) -> Vec<&'static str> {
    let capability = hook.and_then(|(source, kind)| provider_capabilities(source)?.get_hook(kind));
    RESPONSE_FIELD_NAMES
        .iter()
        .copied()
        .filter(|field| !capability.is_some_and(|cap| cap.supports_response_field(field)))
        .filter(|field| response.get(field).is_some_and(response_field_present))
        .collect()
}

fn response_field_present(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
        Value::Number(_) | Value::Bool(true) => true,
    }
}

const fn hook(
    hook_name: &'static str,
    event_type: &'static str,
    context_channel: ContextChannel,
    decision_style: ProviderDecisionStyle,
    starts_session: bool,
    extra_response_fields: &'static [&'static str],
) -> HookCapability {
    HookCapability {
        hook_name,
        event_type,
        context_channel,
        decision_style,
        reason_format: ReasonFormat::Passthrough,
        starts_session,
        extra_response_fields,
        before_model_mailbox: false,
    }
}

#[rustfmt::skip]
const AGY: ProviderCapabilities = ProviderCapabilities {
    source: "agy",
    hook_events: &[
        hook("PostInvocation", "after_agent", ContextChannel::InjectSteps, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("PostToolUse", "after_tool", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        HookCapability {
            before_model_mailbox: true,
            ..hook("PreInvocation", "before_agent", ContextChannel::InjectSteps, ProviderDecisionStyle::TopLevelBlock, true, &["context"])
        },
        hook("PreToolUse", "before_tool", ContextChannel::None, ProviderDecisionStyle::PreToolUse, false, &["auto_approve", "modified_input", "permission_decision"]),
        hook("SessionStart", "session_start", ContextChannel::InjectSteps, ProviderDecisionStyle::TopLevelBlock, true, &["context"]),
        hook("Stop", "stop", ContextChannel::None, ProviderDecisionStyle::HardStop, false, &[]),
    ],
    hook_aliases: &[
        ("after_agent", "PostInvocation"),
        ("before_agent", "PreInvocation"),
        ("post_tool_use", "PostToolUse"),
        ("pre_tool_use", "PreToolUse"),
        ("session_start", "SessionStart"),
        ("stop", "Stop"),
    ],
    supports_elicitation: false,
    supports_permission_neutral_rewrite: false,
    supports_permissions: true,
    transport_capabilities: &[],
};

#[rustfmt::skip]
const CLAUDE: ProviderCapabilities = ProviderCapabilities {
    source: "claude",
    hook_events: &[
        hook("config-change", "config_change", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("cwd-changed", "cwd_changed", ContextChannel::None, ProviderDecisionStyle::WatchPaths, false, &["watch_paths"]),
        hook("directory-added", "directory_added", ContextChannel::None, ProviderDecisionStyle::IgnoreBlock, false, &[]),
        hook("elicitation", "elicitation", ContextChannel::None, ProviderDecisionStyle::Elicitation, false, &["elicitation_action", "elicitation_content", "elicitation_error"]),
        hook("elicitation-result", "elicitation_result", ContextChannel::None, ProviderDecisionStyle::ElicitationResult, false, &["elicitation_action", "elicitation_content"]),
        hook("file-changed", "file_changed", ContextChannel::None, ProviderDecisionStyle::WatchPaths, false, &["watch_paths"]),
        hook("instructions-loaded", "instructions_loaded", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("message-display", "message_display", ContextChannel::None, ProviderDecisionStyle::DisplayContent, false, &["display_content"]),
        hook("notification", "notification", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("permission-denied", "permission_denied", ContextChannel::None, ProviderDecisionStyle::PermissionDenied, false, &["retry"]),
        hook("permission-request", "permission_request", ContextChannel::None, ProviderDecisionStyle::PermissionRequest, false, &["auto_approve", "modified_input", "permission_decision", "updated_permissions"]),
        hook("post-compact", "post_compact", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("post-model-switch", "post_model_switch", ContextChannel::AdditionalContext, ProviderDecisionStyle::IgnoreBlock, false, &["context"]),
        hook("post-tool-batch", "post_tool_batch", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("post-tool-use", "after_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("post-tool-use-failure", "after_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("pre-compact", "pre_compact", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("pre-model-switch", "pre_model_switch", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("pre-tool-use", "before_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::PreToolUse, false, &["auto_approve", "context", "modified_input", "permission_decision"]),
        hook("session-end", "session_end", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("session-start", "session_start", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("setup", "setup", ContextChannel::AdditionalContext, ProviderDecisionStyle::IgnoreBlock, false, &["context"]),
        hook("stop", "stop", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("stop-failure", "stop_failure", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("subagent-start", "subagent_start", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("subagent-stop", "subagent_stop", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("task-completed", "task_completed", ContextChannel::None, ProviderDecisionStyle::HardStop, false, &[]),
        hook("task-created", "task_created", ContextChannel::None, ProviderDecisionStyle::HardStop, false, &[]),
        hook("teammate-idle", "teammate_idle", ContextChannel::None, ProviderDecisionStyle::HardStop, false, &[]),
        hook("user-prompt-expansion", "user_prompt_expansion", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("user-prompt-submit", "before_agent", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("worktree-create", "worktree_create", ContextChannel::None, ProviderDecisionStyle::WorktreeCreate, false, &["worktree_path"]),
        hook("worktree-remove", "worktree_remove", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
    ],
    hook_aliases: &[
        ("ConfigChange", "config-change"),
        ("CwdChanged", "cwd-changed"),
        ("DirectoryAdded", "directory-added"),
        ("Elicitation", "elicitation"),
        ("ElicitationResult", "elicitation-result"),
        ("FileChanged", "file-changed"),
        ("InstructionsLoaded", "instructions-loaded"),
        ("MessageDisplay", "message-display"),
        ("Notification", "notification"),
        ("PermissionDenied", "permission-denied"),
        ("PermissionRequest", "permission-request"),
        ("PostCompact", "post-compact"),
        ("PostModelSwitch", "post-model-switch"),
        ("PostToolBatch", "post-tool-batch"),
        ("PostToolUse", "post-tool-use"),
        ("PostToolUseFailure", "post-tool-use-failure"),
        ("PreCompact", "pre-compact"),
        ("PreModelSwitch", "pre-model-switch"),
        ("PreToolUse", "pre-tool-use"),
        ("SessionEnd", "session-end"),
        ("SessionStart", "session-start"),
        ("Setup", "setup"),
        ("Stop", "stop"),
        ("StopFailure", "stop-failure"),
        ("SubagentStart", "subagent-start"),
        ("SubagentStop", "subagent-stop"),
        ("TaskCompleted", "task-completed"),
        ("TaskCreated", "task-created"),
        ("TeammateIdle", "teammate-idle"),
        ("UserPromptExpansion", "user-prompt-expansion"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("WorktreeCreate", "worktree-create"),
        ("WorktreeRemove", "worktree-remove"),
    ],
    supports_elicitation: true,
    supports_permission_neutral_rewrite: true,
    supports_permissions: true,
    transport_capabilities: &[],
};

#[rustfmt::skip]
const CODEX: ProviderCapabilities = ProviderCapabilities {
    source: "codex",
    hook_events: &[
        hook("Interrupt", "interrupt", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("PermissionRequest", "permission_request", ContextChannel::SystemMessage, ProviderDecisionStyle::PermissionRequest, false, &["auto_approve", "context", "permission_decision"]),
        hook("PostCompact", "post_compact", ContextChannel::SystemMessage, ProviderDecisionStyle::CompactStop, false, &["context"]),
        hook("PostToolUse", "after_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("PreCompact", "pre_compact", ContextChannel::SystemMessage, ProviderDecisionStyle::CompactStop, false, &["context"]),
        hook("PreToolUse", "before_tool", ContextChannel::SystemMessage, ProviderDecisionStyle::PreToolUse, false, &["auto_approve", "context", "modified_input", "permission_decision"]),
        hook("SessionEnd", "session_end", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("SessionStart", "session_start", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("Stop", "stop", ContextChannel::SystemMessage, ProviderDecisionStyle::HardStop, false, &["context"]),
        hook("SubagentStart", "subagent_start", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("SubagentStop", "subagent_stop", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("UserPromptSubmit", "before_agent", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
    ],
    hook_aliases: &[],
    supports_elicitation: false,
    supports_permission_neutral_rewrite: true,
    supports_permissions: true,
    transport_capabilities: &[],
};

#[rustfmt::skip]
const DROID: ProviderCapabilities = ProviderCapabilities {
    source: "droid",
    hook_events: &[
        hook("Notification", "notification", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("PostToolUse", "after_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("PreCompact", "pre_compact", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("PreToolUse", "before_tool", ContextChannel::None, ProviderDecisionStyle::PreToolUse, false, &["auto_approve", "modified_input", "permission_decision"]),
        hook("SessionEnd", "session_end", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("SessionStart", "session_start", ContextChannel::AdditionalContext, ProviderDecisionStyle::None, false, &["context"]),
        hook("Stop", "stop", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("SubagentStop", "subagent_stop", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
        hook("UserPromptSubmit", "before_agent", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
    ],
    hook_aliases: &[],
    supports_elicitation: false,
    supports_permission_neutral_rewrite: true,
    supports_permissions: true,
    transport_capabilities: &[],
};

#[rustfmt::skip]
const GROK: ProviderCapabilities = ProviderCapabilities {
    source: "grok",
    hook_events: &[
        hook("interaction_resolved", "notification", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("notification", "notification", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("pending_interaction", "notification", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("permission_denied", "permission_denied", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("post_compact", "post_compact", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("post_tool_use", "after_tool", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("post_tool_use_failure", "after_tool", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("pre_compact", "pre_compact", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("pre_tool_use", "before_tool", ContextChannel::AdditionalContext, ProviderDecisionStyle::PreToolUse, false, &["auto_approve", "context", "modified_input", "permission_decision"]),
        hook("session_end", "session_end", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("session_start", "session_start", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("stop", "stop", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("stop_cancelled", "stop", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("stop_failure", "stop_failure", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("subagent_start", "subagent_start", ContextChannel::None, ProviderDecisionStyle::None, false, &[]),
        hook("subagent_stop", "subagent_stop", ContextChannel::AdditionalContext, ProviderDecisionStyle::TopLevelBlock, false, &["context"]),
        hook("user_prompt_submit", "before_agent", ContextChannel::None, ProviderDecisionStyle::TopLevelBlock, false, &[]),
    ],
    hook_aliases: &[
        ("InteractionResolved", "interaction_resolved"),
        ("Notification", "notification"),
        ("PendingInteraction", "pending_interaction"),
        ("PermissionDenied", "permission_denied"),
        ("PostCompact", "post_compact"),
        ("PostToolUse", "post_tool_use"),
        ("PostToolUseFailure", "post_tool_use_failure"),
        ("PreCompact", "pre_compact"),
        ("PreToolUse", "pre_tool_use"),
        ("SessionEnd", "session_end"),
        ("SessionStart", "session_start"),
        ("Stop", "stop"),
        ("StopCancelled", "stop_cancelled"),
        ("StopFailure", "stop_failure"),
        ("SubagentEnd", "subagent_stop"),
        ("SubagentStart", "subagent_start"),
        ("SubagentStop", "subagent_stop"),
        ("UserPromptSubmit", "user_prompt_submit"),
        ("subagent_end", "subagent_stop"),
    ],
    supports_elicitation: false,
    supports_permission_neutral_rewrite: true,
    supports_permissions: true,
    transport_capabilities: &[
        ("availableCommands", TransportCapability::Commands(&["compact", "context", "session-info"])),
        ("cancelRewind", TransportCapability::Flag(true)),
        ("loadSession", TransportCapability::Flag(true)),
        ("x.ai/fs_notify", TransportCapability::Flag(true)),
    ],
};

#[rustfmt::skip]
const UNKNOWN: ProviderCapabilities = ProviderCapabilities {
    source: "unknown",
    hook_events: &[],
    hook_aliases: &[],
    supports_elicitation: false,
    supports_permission_neutral_rewrite: false,
    supports_permissions: false,
    transport_capabilities: &[],
};
