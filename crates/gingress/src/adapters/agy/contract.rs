//! AGY payload aliases and protojson response shaping (Python `adapters/agy_contract.py`
//! and `adapters/agy.py` `translate_from_hook_response`; the hook table lives in the
//! shared capabilities).

use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};

use super::super::acp::PageContext;
use super::super::capabilities::{HookCapability, provider_capabilities};
use super::super::degradation::{AdapterDegradation, ContextError};
use super::super::normalize_adapter_response_reason;
use super::{FORCE_CONTINUE_BUDGET, strip_unbudgeted_force_continue};
use crate::envelope::truthy;

pub(super) const PROVIDER: &str = "agy";

/// `AGY_APPROVAL_DENIED_REASON`.
const APPROVAL_DENIED_REASON: &str =
    "This tool requires user approval, which Antigravity cannot collect; the call is denied.";

/// `AGY_TOOL_MAP`, consulted before the shared ACP names.
pub(super) const TOOL_NAMES: &[(&str, &str)] = &[
    ("list_dir", "Ls"),
    ("run_command", "Bash"),
    ("view_file", "Read"),
    ("find_by_name", "Glob"),
    ("write_to_file", "Write"),
    ("replace_file_content", "Edit"),
    ("grep_search", "Grep"),
    ("call_mcp_tool", "mcp__gobby__call_tool"),
];

/// `AGY_PAYLOAD_ALIASES`.
const PAYLOAD_ALIASES: &[(&str, &str)] = &[
    ("conversationId", "session_id"),
    ("transcriptPath", "transcript_path"),
    ("workspacePaths", "workspace_paths"),
    ("artifactDirectoryPath", "artifact_directory_path"),
    ("modelName", "model"),
    ("stepIdx", "step_idx"),
    ("invocationNum", "invocation_num"),
    ("initialNumSteps", "initial_num_steps"),
    ("executionNum", "execution_num"),
    ("terminationReason", "termination_reason"),
    ("fullyIdle", "fully_idle"),
];

/// The AGY hook contract for a hook name or alias (`get_agy_contract`).
pub(super) fn hook(hook_type: &str) -> Option<&'static HookCapability> {
    provider_capabilities(PROVIDER)?.get_hook(hook_type)
}

/// `normalize_agy_tool_name`: AGY's own table only.
fn tool_name(name: &str) -> &str {
    TOOL_NAMES
        .iter()
        .find_map(|&(from, to)| (from == name).then_some(to))
        .unwrap_or(name)
}

/// `decode_agy_tool_args`.
fn decode_args(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| value.clone()),
        _ => value.clone(),
    }
}

fn normalize_file_args(raw_name: &str, args: &mut Map<String, Value>) {
    if let Some(path @ Value::String(_)) = args.get("Path").cloned() {
        match args.get("file_path") {
            None => {
                args.insert("file_path".into(), path);
            }
            Some(existing) if existing != &path => {
                // Keep both targets visible to the shared mutation path checks.
                if let Some(Value::Array(paths)) = args.get_mut("file_paths") {
                    paths.push(path);
                } else {
                    args.insert("file_paths".into(), Value::Array(vec![path]));
                }
            }
            Some(_) => {}
        }
    }
    if raw_name == "write_file"
        && let Some(content) = args.get("Content").cloned()
    {
        args.entry("content").or_insert(content);
    }
}

/// `normalize_agy_tool_call`. The flag says the returned `tool_input` is the call's own
/// `args` object, which Python shares by reference with `toolCall.args`.
fn tool_call(raw_name: &str, input: Option<&Value>) -> (Vec<(&'static str, Value)>, bool) {
    let mut name = Value::from(tool_name(raw_name));
    let Some(input) = input else {
        return (vec![("tool_name", name)], false);
    };
    let mut tool_input = input.clone();
    let mut shared = input.is_object();
    if raw_name == "call_mcp_tool"
        && let Some(envelope) = input.as_object()
        && let Some(server) = envelope.get("ServerName").and_then(Value::as_str)
        && let Some(tool) = envelope.get("ToolName").and_then(Value::as_str)
        && !server.is_empty()
        && !tool.is_empty()
    {
        name = Value::from(format!("mcp__{server}__{tool}"));
        if let Some(raw_arguments) = envelope.get("Arguments").filter(|value| !value.is_null()) {
            let arguments = decode_args(raw_arguments);
            // Not a JSON object: keep the sender's value so hook normalization marks the
            // input unavailable instead of rules reading the envelope.
            tool_input = if arguments.is_object() {
                arguments
            } else {
                raw_arguments.clone()
            };
            shared = false;
        }
    }
    if matches!(raw_name, "read_file" | "write_file")
        && let Some(args) = tool_input.as_object_mut()
    {
        normalize_file_args(raw_name, args);
    }
    let mut fields = vec![("tool_name", name), ("tool_input", tool_input)];
    if input.is_object() {
        fields.push(("_raw_tool_input", input.clone()));
    }
    (fields, shared)
}

/// `apply_agy_payload_aliases`. Returns the aliased payload and whether its `tool_input`
/// was taken from `toolCall.args` unchanged, so normalization writes reach both.
pub(super) fn apply_payload_aliases(mut data: Map<String, Value>) -> (Map<String, Value>, bool) {
    for &(native, canonical) in PAYLOAD_ALIASES {
        if !data.contains_key(canonical)
            && let Some(value) = data.get(native).cloned()
        {
            data.insert(canonical.into(), value);
        }
    }
    let mut shared = false;
    if let Some(Value::Object(call)) = data.get("toolCall").cloned() {
        let args = call.get("args");
        match call.get("name") {
            Some(Value::String(raw_name)) => {
                let (fields, shares_args) =
                    tool_call(raw_name, args.filter(|value| !value.is_null()));
                for (field, value) in fields {
                    if !data.contains_key(field) {
                        shared |= field == "tool_input" && shares_args;
                        data.insert(field.into(), value);
                    }
                }
            }
            raw_name => {
                if let Some(raw_name) = raw_name
                    && !data.contains_key("tool_name")
                {
                    data.insert("tool_name".into(), raw_name.clone());
                }
                if let Some(args) = args
                    && !data.contains_key("tool_input")
                {
                    shared = args.is_object();
                    data.insert("tool_input".into(), args.clone());
                }
            }
        }
    }
    if !data.get("cwd").is_some_and(truthy)
        && let Some(Value::String(path)) = data
            .get("workspace_paths")
            .and_then(Value::as_array)
            .and_then(|paths| paths.first())
            .cloned()
    {
        data.insert("cwd".into(), Value::String(path));
    }
    (data, shared)
}

/// `_approval_denied_reason`: AGY has no approval prompt, so `ask` becomes an explained deny.
fn approval_denied_reason(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("{APPROVAL_DENIED_REASON} ({reason})"),
        None => APPROVAL_DENIED_REASON.to_owned(),
    }
}

/// Render `response` as AGY protojson stdout. AGY unmarshals it into per-event protobuf
/// messages, so unknown fields such as `continue` fail the tool. `page` pages the
/// `injectSteps` context; a paging failure fails the whole rendering.
pub(super) fn render(
    hook_type: &str,
    response: &HookResponse,
    page: &mut PageContext<'_>,
    record: &dyn Fn(AdapterDegradation<'_>),
) -> Result<Map<String, Value>, ContextError> {
    let name = hook(hook_type).map(|hook| hook.hook_name);
    let denied = matches!(response.decision, HookDecision::Deny | HookDecision::Block);
    let reason = normalize_adapter_response_reason(
        response.decision.as_str(),
        response.reason.as_deref(),
        PROVIDER,
        Some(hook_type),
        record,
    );
    let mut result = Map::new();
    match name {
        Some(name @ ("SessionStart" | "PreInvocation" | "PostInvocation")) => {
            let mut steps = Vec::new();
            // Always page: a step with nothing fresh still carries the queued remainder.
            let context = page(&response.context_contributors())?;
            if !context.is_empty() {
                steps.push(json!({"ephemeralMessage": context}));
            }
            if let Some(message) = response.system_message.as_deref().filter(|m| !m.is_empty()) {
                steps.push(json!({"userMessage": message}));
            }
            if name == "PostInvocation" && denied {
                result.insert("terminationBehavior".into(), Value::from("force_continue"));
                if let Some(reason) = reason
                    && !steps
                        .iter()
                        .any(|step| step["ephemeralMessage"].as_str() == Some(reason))
                {
                    steps.push(json!({"ephemeralMessage": reason}));
                }
            }
            if !steps.is_empty() {
                result.insert("injectSteps".into(), Value::Array(steps));
            }
        }
        None | Some("PostToolUse") => {}
        Some("Stop") => {
            if denied {
                result.insert("decision".into(), Value::from("continue"));
                if let Some(reason) = reason {
                    result.insert("reason".into(), Value::from(reason));
                }
            }
        }
        Some(_) => {
            // `permission_decision` holds only allow or deny here, so Python's branch for
            // an unvalidated `ask` permission has no Rust input.
            let (decision, reason) = if denied {
                // First block wins: neither an explicit allow nor auto-approval overrides it.
                (Some("deny"), reason.map(str::to_owned))
            } else if let Some(permission) = response.permission_decision {
                match permission {
                    PermissionDecision::Allow => (Some("allow"), reason.map(str::to_owned)),
                    // A permission deny carries no blocking rule's reason, and AGY shows
                    // the agent only "denied by pre-tool hook: <reason>".
                    PermissionDecision::Deny => (
                        Some("deny"),
                        reason
                            .or_else(|| {
                                normalize_adapter_response_reason(
                                    "deny",
                                    response.reason.as_deref(),
                                    PROVIDER,
                                    Some(hook_type),
                                    record,
                                )
                            })
                            .map(str::to_owned),
                    ),
                }
            } else if response.auto_approve {
                (Some("allow"), reason.map(str::to_owned))
            } else if response.decision == HookDecision::Ask {
                // AGY cannot prompt the user, so an approval request fails closed.
                (Some("deny"), Some(approval_denied_reason(reason)))
            } else {
                (None, reason.map(str::to_owned))
            };
            if let Some(decision) = decision {
                result.insert("decision".into(), Value::from(decision));
            }
            if let Some(reason) = reason {
                result.insert("reason".into(), Value::from(reason));
            }
            if let Some(input) = &response.modified_input {
                result.insert("overwrite".into(), Value::Object(input.clone()));
            }
        }
    }
    if let Some(budget) = response.metadata.get(FORCE_CONTINUE_BUDGET) {
        let count = budget.as_u64().and_then(|count| u32::try_from(count).ok());
        result = strip_unbudgeted_force_continue(result, count);
    }
    Ok(result)
}
