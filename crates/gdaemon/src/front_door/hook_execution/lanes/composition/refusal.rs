//! The tool calls the door itself refuses. Python refuses them where its tool handler begins, so
//! a rule's block and a webhook's block come first, and a rule bypass skips neither refusal.

use gobby_sessions::execution_chain::{FUNCTIONS_EXEC_NAMES, validate_functions_exec_wrapper};
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::Value;

use crate::hook_handlers::tool::shell_cwd_refusal;

/// The door's refusal of a tool call (_tool.py:64-85 and :100-110): a shell whose working
/// directory is unproven and which may write, then a Codex wrapper that is not one literal
/// command. `on_node` picks the retry text of the machine the hook came from.
pub(super) fn refusal(event: &HookEvent, on_node: bool) -> Option<HookResponse> {
    if event.event_type != HookEventType::BeforeTool {
        return None;
    }
    let proved = |key: &str| event.metadata.get(key) == Some(&Value::Bool(true));
    if proved("_native_shell_cwd_unproven") && !proved("_native_shell_read_only") {
        let detail = event
            .metadata
            .get("_native_shell_cwd_refusal")
            .and_then(Value::as_str);
        return Some(shell_cwd_refusal(on_node, detail));
    }
    let tool = event.data.get("tool_name").and_then(Value::as_str)?;
    let native = event
        .metadata
        .get("_native_hook_type")
        .and_then(Value::as_str);
    if event.source != SessionSource::Codex
        || !FUNCTIONS_EXEC_NAMES.contains(&tool)
        || native == Some("PreToolUse")
    {
        return None;
    }
    let reason = event
        .data
        .get("arguments")
        .or_else(|| event.data.get("tool_input"))
        .and_then(validate_functions_exec_wrapper)?;
    Some(HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason),
        ..HookResponse::default()
    })
}

#[cfg(test)]
mod tests;
