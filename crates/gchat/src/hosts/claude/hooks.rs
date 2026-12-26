//! Answers to the CLI's hooks and permission requests, under the authority of one turn.
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::acp::CallbackError;
use gobby_core::acp::claude::{ClaudeControlCallback, ClaudeControlRequest};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use super::Chat;
use super::delivery::{Anchor, Delivery};
use super::ports::StagedContext;
use crate::build_compaction_context;
use crate::hosts::state::Callbacks;
use crate::turn_hooks::{ToolCall, ToolGate, ToolRefusal, ToolResult};

const TURN_OVER: &str = "This turn is over";
const UNUSABLE_CALL: &str = "The tool call cannot be judged";
const NOT_AVAILABLE: &str = "Tool permissions are not available";
const CONTEXT_FAILED: &str = "Session context is unavailable";

/// What the callbacks of the running turn may use. It is gone when the turn ends.
pub(super) struct Turn {
    pub callbacks: Callbacks,
    pub request_id: String,
    /// Context the prompt hook still has to send.
    pub parts: Mutex<Vec<String>>,
    /// Held while an answer takes from the queue and while the queue is stored.
    pub delivery: AsyncMutex<Delivery<StagedContext>>,
    /// Session context could not be read, which ends the turn.
    pub failed: Notify,
}

pub(super) fn control(chat: Weak<Chat>) -> ClaudeControlCallback {
    Arc::new(move |request| {
        let chat = chat.upgrade();
        Box::pin(async move {
            let chat = chat.as_deref();
            match request {
                ClaudeControlRequest::Hook(request) => Ok(hook(chat, &request["input"]).await),
                ClaudeControlRequest::Permission(request) => {
                    let reason = refuse(
                        chat,
                        &request["tool_name"],
                        &request["input"],
                        &request["tool_use_id"],
                    )
                    .await;
                    Ok(json!({"behavior": "deny", "message": reason}))
                }
                ClaudeControlRequest::Mcp(_) => Err(CallbackError(NOT_AVAILABLE.into())),
            }
        })
    })
}

async fn hook(chat: Option<&Chat>, input: &Value) -> Value {
    if let Some(chat) = chat {
        chat.report_transcript(input).await;
    }
    match input["hook_event_name"].as_str() {
        Some("PreToolUse") => {
            let (name, arguments) = (&input["tool_name"], &input["tool_input"]);
            let reason = refuse(chat, name, arguments, &input["tool_use_id"]).await;
            json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})
        }
        Some(name) => {
            let running = chat.and_then(|chat| Some((chat, chat.turn()?)));
            let Some((chat, turn)) = running else {
                return json!({});
            };
            match name {
                "UserPromptSubmit" => chat.prompt_hook(&turn).await,
                "PostToolUse" => chat.tool_hook(&turn, input).await,
                "PreCompact" => chat.compaction_hook(&turn, input).await,
                _ => json!({}),
            }
        }
        None => json!({}),
    }
}

/// Judge one tool call and return why it may not run. No call may run yet.
async fn refuse(chat: Option<&Chat>, name: &Value, input: &Value, id: &Value) -> String {
    let Some(turn) = chat.and_then(Chat::turn) else {
        return TURN_OVER.into();
    };
    let Some(name) = name.as_str().filter(|name| !name.is_empty()) else {
        return UNUSABLE_CALL.into();
    };
    if !input.is_object() {
        return UNUSABLE_CALL.into();
    }
    let Ok(hooks) = turn.callbacks.hooks(&turn.request_id) else {
        return TURN_OVER.into();
    };
    let call = ToolCall {
        name: name.into(),
        input: input.clone(),
        tool_use_id: id.as_str().map(Into::into),
    };
    match hooks.before_tool(call).await.gate {
        ToolGate::Refuse(ToolRefusal::Hook(reason)) => reason,
        ToolGate::Refuse(refusal) => refusal.to_string(),
        ToolGate::Allow(_) | ToolGate::Ask(_) => NOT_AVAILABLE.into(),
    }
}

/// Context given to a subagent never reaches the main agent.
fn from_subagent(input: &Value) -> bool {
    input["agent_id"].as_str().is_some_and(|id| !id.is_empty())
        || input["transcript_path"].as_str().is_some_and(|path| {
            Path::new(path)
                .components()
                .any(|part| part.as_os_str() == "subagents")
        })
}

fn answer(name: &str, context: Option<String>) -> Value {
    context.map_or_else(
        || json!({}),
        |context| {
            json!({"hookSpecificOutput": {
                "hookEventName": name, "additionalContext": context,
            }})
        },
    )
}

impl Chat {
    fn turn(&self) -> Option<Arc<Turn>> {
        self.state().turn.clone()
    }

    async fn report_transcript(&self, input: &Value) {
        let path = input["transcript_path"].as_str();
        let Some(path) = path.filter(|path| !path.is_empty() && !from_subagent(input)) else {
            return;
        };
        if std::mem::replace(&mut self.state().transcript_reported, true) {
            return;
        }
        if self
            .port
            .transcript(&self.target, Path::new(path))
            .await
            .is_err()
        {
            self.state().transcript_reported = false;
        }
    }

    async fn prompt_hook(&self, turn: &Turn) -> Value {
        let parts = std::mem::take(&mut *turn.parts.lock().unwrap_or_else(PoisonError::into_inner));
        match self.page(turn, Anchor::Prompt, parts).await {
            Ok(context) => answer("UserPromptSubmit", context),
            Err(()) => json!({"decision": "block", "reason": CONTEXT_FAILED}),
        }
    }

    async fn tool_hook(&self, turn: &Turn, input: &Value) -> Value {
        let Ok(hooks) = turn.callbacks.hooks(&turn.request_id) else {
            return json!({});
        };
        let name = input["tool_name"].as_str().unwrap_or_default();
        let id = input["tool_use_id"].as_str().map(str::to_owned);
        let mcp = name
            .strip_prefix("mcp__")
            .and_then(|name| name.split_once("__"));
        let result = ToolResult {
            name: name.into(),
            input: input["tool_input"].clone(),
            response: input["tool_response"].clone(),
            is_error: None,
            tool_use_id: id.clone(),
            pending: false,
            mcp_server: mcp.map(|(server, _)| server.into()),
            mcp_tool: mcp.map(|(_, tool)| tool.into()),
        };
        let own = hooks.after_tool(result).await.take();
        let context = match id {
            Some(id) if !from_subagent(input) => {
                let parts = own.into_iter().collect();
                self.page(turn, Anchor::Tool(id), parts)
                    .await
                    .unwrap_or_default()
            }
            _ => own,
        };
        answer("PostToolUse", context)
    }

    async fn compaction_hook(&self, turn: &Turn, input: &Value) -> Value {
        let Ok(hooks) = turn.callbacks.hooks(&turn.request_id) else {
            return json!({});
        };
        let trigger = input["trigger"].as_str().unwrap_or("auto");
        let mut parts = vec![{
            let launch = self.launch.lock().await;
            build_compaction_context(
                launch
                    .session_ref
                    .as_deref()
                    .unwrap_or(&self.target.session_id),
                Some(&self.target.project_id),
                launch.cwd.to_str(),
                Some("claude"),
            )
        }];
        parts.extend(hooks.pre_compact(trigger).await.take());
        // An automatic compaction does not say whether it is a subagent's.
        let context = if trigger == "manual" && !from_subagent(input) {
            self.page(turn, Anchor::Compaction, parts)
                .await
                .unwrap_or_default()
        } else {
            Some(parts.join("\n\n"))
        };
        answer("PreCompact", context)
    }

    /// Take what fits one answer. Nothing is stored before Claude has the answer.
    async fn page(
        &self,
        turn: &Turn,
        anchor: Anchor,
        parts: Vec<String>,
    ) -> Result<Option<String>, ()> {
        let mut delivery = turn.delivery.lock().await;
        let staged = delivery.latest();
        let paged = self.port.page(&self.target, staged, &[], parts).await;
        let Ok((context, staged)) = paged else {
            turn.failed.notify_one();
            return Err(());
        };
        if context.is_some() || matches!(anchor, Anchor::Prompt) {
            delivery.answered(anchor, staged);
        }
        Ok(context)
    }
}
