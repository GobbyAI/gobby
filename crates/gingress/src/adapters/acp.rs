//! Shared ACP hook translation (Python `adapters/acp_hook_adapter.py` and
//! `adapters/acp_tool_names.py`).

use gobby_workflows::definitions::{ElicitationAction, PermissionDecision};
use gobby_workflows::event::{
    ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
};
use gobby_workflows::normalize::{ShellError, normalize_tool_fields};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};
use time::{OffsetDateTime, UtcOffset};

use super::capabilities::{ContextChannel, HookCapability, ProviderCapabilities};
use super::degradation::{AdapterDegradation, ContextError, record_unsupported_response_fields};
use super::{
    ADAPTER_EMPTY_BLOCK_REASON_SENTINEL, SessionMetadataOptions, normalize_adapter_response_reason,
    parse_enqueued_at, session_metadata_lines, system_message_has_session_banner,
};
use crate::envelope::{AdapterDelivery, truthy};

/// `ACP_TOOL_NAME_MAP`.
pub const ACP_TOOL_NAMES: &[(&str, &str)] = &[
    ("run_shell_command", "Bash"),
    ("RunShellCommand", "Bash"),
    ("ShellTool", "Bash"),
    ("read_file", "Read"),
    ("ReadFile", "Read"),
    ("ReadFileTool", "Read"),
    ("write_file", "Write"),
    ("WriteFile", "Write"),
    ("WriteFileTool", "Write"),
    ("edit_file", "Edit"),
    ("EditFile", "Edit"),
    ("EditFileTool", "Edit"),
    ("replace", "Edit"),
    ("Replace", "Edit"),
    ("ReplaceTool", "Edit"),
    ("GlobTool", "Glob"),
    ("glob", "Glob"),
    ("GrepTool", "Grep"),
    ("grep", "Grep"),
    ("grep_search", "Grep"),
    ("search_file_content", "Grep"),
    ("SearchText", "Grep"),
    ("list_directory", "Ls"),
    ("ListDirectory", "Ls"),
    ("ls", "Ls"),
    ("web_fetch", "Fetch"),
    ("FetchTool", "Fetch"),
    ("call_tool", "mcp__gobby__call_tool"),
    ("list_mcp_servers", "mcp__gobby__list_mcp_servers"),
    ("list_tools", "mcp__gobby__list_tools"),
    ("get_tool_schema", "mcp__gobby__get_tool_schema"),
    ("search_tools", "mcp__gobby__search_tools"),
    ("recommend_tools", "mcp__gobby__recommend_tools"),
    ("mcp_gobby_call_tool", "mcp__gobby__call_tool"),
    ("mcp_gobby_list_mcp_servers", "mcp__gobby__list_mcp_servers"),
    ("mcp_gobby_list_tools", "mcp__gobby__list_tools"),
    ("mcp_gobby_get_tool_schema", "mcp__gobby__get_tool_schema"),
    ("mcp_gobby_search_tools", "mcp__gobby__search_tools"),
    ("mcp_gobby_recommend_tools", "mcp__gobby__recommend_tools"),
    ("mcp_gobby_set_variable", "mcp__gobby__set_variable"),
    ("mcp_gobby_get_variable", "mcp__gobby__get_variable"),
    ("activate_skill", "Skill"),
    ("delegate_to_agent", "Task"),
];

fn lookup<'a>(table: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    table
        .iter()
        .find_map(|&(from, to)| (from == name).then_some(to))
}

/// `normalize_acp_tool_name`.
pub fn normalize_acp_tool_name(name: &str) -> &str {
    lookup(ACP_TOOL_NAMES, name).unwrap_or(name)
}

/// One ACP provider's tables: its source, capabilities and provider tool names.
pub struct AcpProvider {
    pub source: SessionSource,
    pub capabilities: &'static ProviderCapabilities,
    /// Provider tool names, consulted before [`ACP_TOOL_NAMES`].
    pub tool_names: &'static [(&'static str, &'static str)],
}

impl AcpProvider {
    /// `normalize_tool_name`.
    pub fn normalize_tool_name<'a>(&self, name: &'a str) -> &'a str {
        lookup(self.tool_names, name).unwrap_or_else(|| normalize_acp_tool_name(name))
    }

    /// `EVENT_MAP`, keyed by the exact hook name.
    pub fn event_hook(&self, hook_type: &str) -> Option<&'static HookCapability> {
        self.capabilities
            .hook_events
            .iter()
            .find(|hook| hook.hook_name == hook_type)
    }

    /// `HOOK_EVENT_NAME_MAP.get(hook_type, hook_type)`.
    pub fn canonical_hook<'a>(&self, hook_type: &'a str) -> &'a str {
        lookup(self.capabilities.hook_aliases, hook_type).unwrap_or(hook_type)
    }

    /// `_response_hook_event_name`.
    fn response_hook_event_name<'a>(&self, hook_type: &'a str) -> Option<&'a str> {
        if hook_type.is_empty() {
            None
        } else if self.event_hook(hook_type).is_some() {
            Some(hook_type)
        } else {
            lookup(self.capabilities.hook_aliases, hook_type)
        }
    }
}

/// Python's `str()` of a scalar JSON value.
fn python_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(true) => Some("True".into()),
        Value::Bool(false) => Some("False".into()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// The CLI session id an ACP delivery's event carries: its input's first truthy
/// `session_id` or `sessionId`, as Python's `str()`.
pub fn session_external_id(input: &Map<String, Value>) -> Option<String> {
    first_truthy(input, &["session_id", "sessionId"]).and_then(python_text)
}

fn first_truthy<'a>(data: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| data.get(*key))
        .find(|value| truthy(value))
}

fn offset_time(raw: &str) -> Option<OffsetDateTime> {
    let parsed = parse_enqueued_at(raw)?;
    let nanos = i128::from(parsed.timestamp()) * 1_000_000_000
        + i128::from(parsed.timestamp_subsec_nanos());
    let offset = UtcOffset::from_whole_seconds(parsed.offset().local_minus_utc()).ok()?;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()?
        .checked_to_offset(offset)
}

/// ghook's enqueue clock first, then the provider timestamp; an unparseable value falls
/// back to ghook's clock, then to now.
fn event_timestamp(delivery: &AdapterDelivery<'_>, input: &Map<String, Value>) -> OffsetDateTime {
    let enqueued = delivery
        .enqueued_at
        .as_deref()
        .filter(|raw| !raw.is_empty());
    let stamped = match enqueued {
        Some(raw) => Some(raw),
        // A non-string timestamp fails Python's parse and takes the fallback.
        None => input
            .get("timestamp")
            .filter(|value| truthy(value))
            .map(|value| value.as_str().unwrap_or_default()),
    };
    stamped
        .and_then(offset_time)
        .or_else(|| enqueued.and_then(offset_time))
        .unwrap_or_else(OffsetDateTime::now_utc)
}

/// `ACPHookAdapter.translate_to_hook_event` for an already canonical `hook_type`.
/// `provider_data` is the provider's `_normalize_event_data` step that precedes the
/// shared ACP normalization.
pub fn translate_event<B: NodeCheckoutBackend>(
    provider: &AcpProvider,
    hook_type: &str,
    delivery: &AdapterDelivery<'_>,
    reads: &mut CheckoutReads<'_, B>,
    provider_data: impl FnOnce(&mut Map<String, Value>),
) -> Result<HookEvent, ShellError> {
    let input = delivery.input_data.as_object().cloned().unwrap_or_default();
    let event_type = provider
        .event_hook(hook_type)
        .and_then(|hook| HookEventType::from_wire(hook.event_type))
        .unwrap_or(HookEventType::Notification);
    let session_id = session_external_id(&input).unwrap_or_default();

    let mut metadata = Map::new();
    if let Some(original) = first_truthy(&input, &["tool_name", "toolName"]).and_then(python_text) {
        let normalized = provider.normalize_tool_name(&original).to_owned();
        metadata.insert("original_tool_name".into(), Value::String(original));
        metadata.insert("normalized_tool_name".into(), Value::String(normalized));
    }
    metadata.insert("_native_hook_type".into(), Value::from(hook_type));
    if let Some(id) = delivery
        .platform_session_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        metadata.insert("_platform_session_id".into(), Value::from(id));
    }

    let mut data = input.clone();
    provider_data(&mut data);
    if let Some(Value::String(name)) =
        first_truthy(&data, &["tool_name", "toolName", "function_name"]).cloned()
    {
        let normalized = provider.normalize_tool_name(&name).to_owned();
        data.insert("tool_name".into(), Value::String(normalized));
    }
    normalize_tool_fields(reads, &mut data, false)?;
    if !data.contains_key("response")
        && let Some(reply) = data.get("prompt_response").cloned()
    {
        data.insert("response".into(), reply);
    }

    Ok(HookEvent {
        event_type,
        session_id,
        source: provider.source,
        timestamp: event_timestamp(delivery, &input),
        data,
        machine_id: input
            .get("machine_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cwd: input.get("cwd").and_then(Value::as_str).map(str::to_owned),
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata,
        lifecycle: Default::default(),
    })
}

fn object(value: &Option<Map<String, Value>>) -> Value {
    value.clone().map_or(Value::Null, Value::Object)
}

/// The response fields Python's degradation check reads, by field name. Only presence
/// matters there, so enum fields carry their wire names.
fn present_response_fields(response: &HookResponse) -> Value {
    let permission = response.permission_decision.map(|decision| match decision {
        PermissionDecision::Allow => "allow",
        PermissionDecision::Deny => "deny",
    });
    let elicitation = response.elicitation_action.map(|action| match action {
        ElicitationAction::Accept => "accept",
        ElicitationAction::Decline => "decline",
        ElicitationAction::Cancel => "cancel",
    });
    let permissions = response
        .updated_permissions
        .clone()
        .map(|items| Value::Array(items.into_iter().map(Value::Object).collect()));
    Value::Object(Map::from_iter([
        ("auto_approve".into(), Value::Bool(response.auto_approve)),
        ("context".into(), Value::from(response.context.clone())),
        ("decision".into(), Value::from(response.decision.as_str())),
        (
            "display_content".into(),
            Value::from(response.display_content.clone()),
        ),
        ("elicitation_action".into(), Value::from(elicitation)),
        (
            "elicitation_content".into(),
            object(&response.elicitation_content),
        ),
        (
            "elicitation_error".into(),
            Value::from(response.elicitation_error.clone()),
        ),
        ("metadata".into(), Value::Object(response.metadata.clone())),
        ("modified_input".into(), object(&response.modified_input)),
        ("modify_args".into(), object(&response.modify_args)),
        ("permission_decision".into(), Value::from(permission)),
        ("reason".into(), Value::from(response.reason.clone())),
        ("retry".into(), Value::Bool(response.retry)),
        (
            "system_message".into(),
            Value::from(response.system_message.clone()),
        ),
        (
            "trigger_action".into(),
            Value::from(response.trigger_action.clone()),
        ),
        (
            "updated_permissions".into(),
            permissions.unwrap_or(Value::Null),
        ),
        (
            "watch_paths".into(),
            Value::from(response.watch_paths.clone()),
        ),
        (
            "worktree_path".into(),
            Value::from(response.worktree_path.clone()),
        ),
    ]))
}

/// Hooks whose additional context carries the first-hook session metadata.
const METADATA_CONTEXT_HOOKS: &[&str] = &[
    "SessionStart",
    "BeforeAgent",
    "BeforeTool",
    "AfterTool",
    "session_start",
    "user_prompt_submit",
    "pre_tool_use",
    "post_tool_use",
];

/// Turns context parts into the delivered additional context. Production callers page
/// through the session's carried queue with `degradation::page_context`.
pub type PageContext<'p> = dyn FnMut(&[ContextPart]) -> Result<String, ContextError> + 'p;

/// `ACPHookAdapter.translate_from_hook_response`.
pub fn render_response(
    provider: &AcpProvider,
    hook_type: &str,
    response: &HookResponse,
    page: &mut PageContext<'_>,
    record: &dyn Fn(AdapterDegradation<'_>),
) -> Result<Map<String, Value>, ContextError> {
    let source = provider.source.as_str();
    let capability = provider.capabilities.get_hook(hook_type);
    let hook_event_name = provider.response_hook_event_name(hook_type);
    let resolved = hook_event_name.unwrap_or(hook_type);
    let denied = matches!(response.decision, HookDecision::Deny | HookDecision::Block);
    let recoverable =
        capability.is_some_and(|hook| matches!(hook.event_type, "before_tool" | "after_tool"));
    let mut proceed = !denied || recoverable;
    record_unsupported_response_fields(
        &present_response_fields(response),
        source,
        Some(hook_type),
        record,
    );
    let reason = normalize_adapter_response_reason(
        response.decision.as_str(),
        response.reason.as_deref(),
        source,
        Some(hook_type),
        record,
    );
    if denied && reason == Some(ADAPTER_EMPTY_BLOCK_REASON_SENTINEL) {
        proceed = false;
    }

    let decision = if denied {
        "deny"
    } else {
        response.decision.as_str()
    };
    let mut result = Map::from_iter([
        ("decision".into(), Value::from(decision)),
        ("continue".into(), Value::Bool(proceed)),
    ]);
    if let Some(reason) = reason {
        result.insert("reason".into(), Value::from(reason));
    }

    let session_start = matches!(resolved, "SessionStart" | "session_start");
    let channel = capability.map_or(ContextChannel::AdditionalContext, |hook| {
        hook.context_channel
    });
    let mut hook_specific = Map::new();
    let mut parts = response.context_contributors();
    if let Some(message) = response
        .system_message
        .as_ref()
        .filter(|text| !text.is_empty())
    {
        if session_start {
            parts.insert(0, ("system_message".into(), message.clone()));
        } else {
            result.insert("systemMessage".into(), Value::from(message.as_str()));
        }
    }
    let metadata_hook = METADATA_CONTEXT_HOOKS.contains(&resolved);
    if metadata_hook && !response.metadata.is_empty() {
        let lines = session_metadata_lines(
            &Value::Object(response.metadata.clone()),
            SessionMetadataOptions {
                session_id: !(session_start
                    && system_message_has_session_banner(response.system_message.as_deref())),
                ..SessionMetadataOptions::default()
            },
        );
        if !lines.is_empty() {
            parts.push(("metadata".into(), lines.join("\n")));
        }
    }
    if metadata_hook
        && !parts.is_empty()
        && let Some(name) = hook_event_name
    {
        hook_specific.insert("hookEventName".into(), Value::from(name));
    }
    if let Some(args) = response
        .modify_args
        .as_ref()
        .filter(|args| !args.is_empty())
    {
        match resolved {
            "BeforeModel" => {
                hook_specific.insert("llm_request".into(), Value::Object(args.clone()));
            }
            "BeforeToolSelection" => {
                hook_specific.insert("toolConfig".into(), Value::Object(args.clone()));
            }
            _ => {}
        }
    }
    if channel == ContextChannel::AdditionalContext {
        // Always page: a delivery with nothing fresh still carries the queued remainder.
        let context = page(&parts)?;
        if !context.is_empty() {
            hook_specific.insert("additionalContext".into(), Value::String(context));
            // A carried page may have no fresh contributors. Preserve prior framing order.
            if metadata_hook
                && !hook_specific.contains_key("hookEventName")
                && let Some(name) = hook_event_name
            {
                hook_specific.insert("hookEventName".into(), Value::from(name));
            }
        }
    }
    if !hook_specific.is_empty() {
        result.insert("hookSpecificOutput".into(), Value::Object(hook_specific));
    }
    Ok(result)
}
