//! acp is unavailable until its provider host is installed.

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use gobby_core::acp::{PreToolCallback, PreToolDecision, normalize_acp_tool_name};
#[cfg(test)]
use gobby_sessions::approval_policy::approval_key_for_tool;

#[cfg(test)]
use super::state::Callbacks;
#[cfg(test)]
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolRefusal};

pub(super) struct Host;

#[cfg(all(test, unix))]
mod running;
impl super::ProviderHost for Host {}

#[cfg(test)]
pub(super) fn permission_callback(callbacks: Callbacks, turn: String) -> PreToolCallback {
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
            let name = normalize_acp_tool_name(&request.tool_name);
            let answer = hooks
                .before_tool(ToolCall {
                    name: name.into(),
                    input: request.tool_input.clone(),
                    tool_use_id: Some(call_id.clone()),
                })
                .await;
            match answer.gate {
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

#[cfg(test)]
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
