//! acp is unavailable until its provider host is installed.

use std::sync::Arc;

use gobby_core::acp::{PreToolCallback, PreToolDecision, normalize_acp_tool_name};
use gobby_sessions::approval_policy::approval_key_for_tool;

use super::state::Callbacks;
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolRefusal};

mod configured;
pub use configured::{AcpProviderConfig, ConfiguredAcpHost};
mod output;
mod running;

pub(super) struct Host;
pub(super) struct Unavailable;
impl super::ProviderHost for Unavailable {}
impl super::ProviderHost for Host {}

#[cfg(test)]
pub(super) fn permission_callback(callbacks: Callbacks, turn: String) -> PreToolCallback {
    provider_permission_callback(callbacks, turn, false)
}

fn provider_permission_callback(callbacks: Callbacks, turn: String, agy: bool) -> PreToolCallback {
    Arc::new(move |request| {
        let callbacks = callbacks.clone();
        let turn = turn.clone();
        Box::pin(async move {
            let deny = Some(PreToolDecision::Deny { reason: None });
            let Some(scope) = request.permission else {
                return Ok(deny);
            };
            let Some(call_id) = request.tool_use_id.filter(|id| !id.trim().is_empty()) else {
                return Ok(deny);
            };
            let Some(original) = request.tool_input.as_object() else {
                return Ok(deny);
            };
            if scope.provider_session_id != scope.prompt_session_id
                || scope.prompt_session_id.is_empty()
            {
                return Ok(deny);
            }
            let Ok(hooks) = callbacks.hooks(&turn) else {
                return Ok(deny);
            };
            let name = tool_name(&request.tool_name);
            if !(known_tool(name) || agy && name == "WebSearch")
                || (matches!(
                    scope.tool_call["kind"].as_str(),
                    Some("edit" | "delete" | "move")
                ) && !matches!(name, "Write" | "Edit" | "NotebookEdit"))
            {
                return Ok(deny);
            }
            let answer = hooks
                .before_tool(ToolCall {
                    name: name.into(),
                    input: request.tool_input.clone(),
                    tool_use_id: Some(call_id.clone()),
                })
                .await;
            match answer.gate {
                ToolGate::Allow(ToolInput::Replaced(input)) if agy && name == "Bash" => {
                    Ok(Some(PreToolDecision::Deny {
                        reason: input["command"].as_str().map(str::to_owned),
                    }))
                }
                ToolGate::Allow(input) => Ok(Some(permission_reply(input))),
                ToolGate::Ask(ask) => {
                    let key = approval_key_for_tool(name, original);
                    if ask.input() != &request.tool_input
                        || callbacks
                            .approval_without_call(&turn, &call_id, &key, original.clone())
                            .await
                            .is_err()
                    {
                        return Ok(deny);
                    }
                    Ok(match ask.confirm().await {
                        Ok(input) => Some(permission_reply(input)),
                        Err(_) => deny,
                    })
                }
                ToolGate::Refuse(
                    ToolRefusal::Item
                    | ToolRefusal::Hook(_)
                    | ToolRefusal::HookFailed
                    | ToolRefusal::HookSession
                    | ToolRefusal::OutsideProject
                    | ToolRefusal::PlanMode
                    | ToolRefusal::Metadata
                    | ToolRefusal::ApprovalUnconfirmed
                    | ToolRefusal::Stopped,
                ) => Ok(deny),
            }
        })
    })
}

fn tool_name(name: &str) -> &str {
    match name {
        "fs/write_text_file" | "write_text_file" => "Write",
        _ => normalize_acp_tool_name(name),
    }
}

fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "Ls"
            | "Fetch"
            | "Write"
            | "Edit"
            | "NotebookEdit"
            | "Bash"
            | "Task"
            | "Skill"
            | "mcp__gobby__call_tool"
            | "mcp__gobby__list_mcp_servers"
            | "mcp__gobby__list_tools"
            | "mcp__gobby__get_tool_schema"
            | "mcp__gobby__search_tools"
            | "mcp__gobby__recommend_tools"
            | "mcp__gobby__set_variable"
            | "mcp__gobby__get_variable"
    )
}

pub(super) fn permission_reply(input: ToolInput) -> PreToolDecision {
    match input {
        ToolInput::Unchanged(_) => PreToolDecision::Allow {
            private_payload: None,
        },
        ToolInput::Replaced(_) => PreToolDecision::Deny { reason: None },
    }
}

#[cfg(all(test, unix))]
pub(super) mod tests;
