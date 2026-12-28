//! Decides each tool call of the running turn: the rules, then the user where one is needed.
use std::sync::PoisonError;
use std::time::Duration;

use gobby_sessions::approval_policy::{approval_key_for_tool, normalize_stored_approval_key};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::Chat;
use super::hooks::{TURN_OVER, Turn, subagent};
use super::plan_file::read_plan;
use crate::hosts::interactions::{PlanOutcome, QUESTION_TIMED_OUT};
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolRefusal, TurnHooks};
use crate::ws_config::ChatMode;
use crate::ws_reconnect::ReconnectPlan;

/// Longer than a user has for an answer, and shorter than the CLI waits for a hook. A hook
/// that is late could let the call run.
const DECISION_LIMIT: Duration = Duration::from_secs(650);

const UNUSABLE_CALL: &str = "The tool call cannot be judged";
const TOO_LATE: &str = "The decision about this tool call took too long";
const CHANGED: &str = "The rules changed while the user decided";
const DECLINED: &str = "The user did not approve this tool call";
const NO_ANSWER: &str = "The user did not answer the question";
const BATCHED_EDIT: &str = "MultiEdit is not available. Use Edit for each change";
const SUBAGENT_PLAN: &str = "A subagent cannot enter or leave plan mode";
const NO_PLAN: &str = "No plan content found. Include the plan in ExitPlanMode, or write it to \
    a .gobby/plans/*.md or .claude/plans/*.md file first, then call ExitPlanMode.";
const PLAN_CHANGED: &str =
    "The plan file changed while the user decided. Call ExitPlanMode again to show the new plan";
const PLAN_TIMED_OUT: &str = "Plan approval timed out; the turn was stopped.";

/// Built-in tools whose effects the shared rules know. Any other asks, except in normal mode
/// where the rules allow it.
const KNOWN_TOOLS: [&str; 22] = [
    "Agent",
    "AskUserQuestion",
    "Bash",
    "BashOutput",
    "Edit",
    "EnterPlanMode",
    "ExitPlanMode",
    "Glob",
    "Grep",
    "KillShell",
    "LS",
    "ListMcpResourcesTool",
    "NotebookEdit",
    "Read",
    "ReadMcpResourceTool",
    "Skill",
    "Task",
    "TodoWrite",
    "ToolSearch",
    "WebFetch",
    "WebSearch",
    "Write",
];

/// The CLI asks twice about one call: in a hook, and then possibly in a permission request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Hook,
    Request,
}

/// What the user decided in the hook. The permission request for the same call takes it once.
pub(super) struct Decided {
    id: String,
    name: String,
    judged: Value,
    released: Result<Value, String>,
}

/// The input the call may run with, or why it may not run.
pub(super) async fn judge(
    chat: Option<&Chat>,
    source: Source,
    message: &Value,
    input: &Value,
) -> Result<Value, String> {
    let Some((chat, turn)) = chat.and_then(|chat| Some((chat, chat.turn()?))) else {
        return Err(TURN_OVER.into());
    };
    let name = message["tool_name"]
        .as_str()
        .filter(|name| !name.is_empty());
    let (Some(name), true) = (name, input.is_object()) else {
        return Err(UNUSABLE_CALL.into());
    };
    let call = ToolCall {
        name: name.into(),
        input: input.clone(),
        tool_use_id: message["tool_use_id"].as_str().map(Into::into),
    };
    let decision = permit(chat, &turn, call, source, subagent(message).is_some());
    timeout(DECISION_LIMIT, decision)
        .await
        .unwrap_or_else(|_| Err(TOO_LATE.into()))
}

async fn permit(
    chat: &Chat,
    turn: &Turn,
    call: ToolCall,
    source: Source,
    from_subagent: bool,
) -> Result<Value, String> {
    let switches_plan = matches!(call.name.as_str(), "EnterPlanMode" | "ExitPlanMode");
    if call.name == "MultiEdit" {
        return Err(BATCHED_EDIT.into());
    }
    if switches_plan && from_subagent {
        return Err(SUBAGENT_PLAN.into());
    }
    let callbacks = &turn.callbacks;
    let hooks = callbacks.hooks(&turn.request_id).map_err(reason)?;
    // While a mode is unsettled, the rules below judge the call as in plan mode.
    if let Ok((mode, _)) = callbacks.permission_state(&turn.request_id) {
        chat.sync_mode(mode).await;
        if mode != ChatMode::Plan {
            chat.state().plan_file = None;
        }
    }

    // Only there does a stored approval cover a tool whose effects the rules do not know. An
    // unsettled mode, or one that changes while the rules judge the call, does not count.
    let is_normal = || {
        let state = callbacks.permission_state(&turn.request_id);
        matches!(state, Ok((ChatMode::Normal, _)))
    };
    let was_normal = is_normal();
    let (judged, ask) = match hooks.before_tool(call.clone()).await.gate {
        ToolGate::Refuse(refusal) => return Err(reason(refusal)),
        ToolGate::Allow(input) => (released(&input).clone(), None),
        ToolGate::Ask(ask) => (ask.input().clone(), Some(ask)),
    };
    // Plan mode only tightens, so nobody is asked to enter it.
    let asks = call.name != "EnterPlanMode"
        && (ask.is_some()
            || !(is_known(&call.name) || (was_normal && is_normal()))
            || matches!(call.name.as_str(), "AskUserQuestion" | "ExitPlanMode"));
    let mut input = judged.clone();
    if asks {
        let stored = match source {
            Source::Request => turn.take_decided(&call, &judged),
            Source::Hook => None,
        };
        let decision = match stored {
            Some(decision) => decision,
            None => {
                let decision = ask_user(chat, turn, &hooks, &call, &judged, from_subagent).await;
                if source == Source::Hook {
                    turn.keep_decided(&call, &judged, &decision);
                }
                decision
            }
        };
        input = decision?;
        // The mode or the rules can have changed while the user decided.
        let again = match ask {
            Some(ask) => ToolGate::Ask(ask),
            None => hooks.before_tool(call.clone()).await.gate,
        };
        match again {
            ToolGate::Refuse(refusal) => return Err(reason(refusal)),
            ToolGate::Allow(again) if *released(&again) == judged => {}
            // This is the input the user has just decided on.
            ToolGate::Ask(ask) if *ask.input() == judged => {
                ask.confirm().await.map_err(reason)?;
            }
            ToolGate::Allow(_) | ToolGate::Ask(_) => return Err(CHANGED.into()),
        }
    }
    if call.name == "EnterPlanMode" {
        callbacks.enter_plan(&turn.request_id).map_err(reason)?;
    }
    if switches_plan {
        // The CLI now changes its mode by itself.
        chat.forget_mode().await;
    }
    Ok(input)
}

/// Ask the user and return the input an approval runs.
async fn ask_user(
    chat: &Chat,
    turn: &Turn,
    hooks: &TurnHooks,
    call: &ToolCall,
    judged: &Value,
    from_subagent: bool,
) -> Result<Value, String> {
    let callbacks = &turn.callbacks;
    let request = turn.request_id.as_str();
    // Without an id no decision can be matched, and the shared code refuses to ask.
    let id = call.tool_use_id.as_deref().unwrap_or_default();
    match call.name.as_str() {
        "AskUserQuestion" => {
            let answered = callbacks.question(request, id, judged.clone(), true).await;
            let answered = answered.map_err(reason)?;
            if answered["answers"] == json!({"error": QUESTION_TIMED_OUT}) {
                return Err(NO_ANSWER.into());
            }
            return Ok(answered);
        }
        "ExitPlanMode" => {
            if let Ok((_, true)) = callbacks.permission_state(request) {
                return Ok(judged.clone());
            }
            let given = judged["plan"]
                .as_str()
                .filter(|plan| !plan.trim().is_empty());
            let file = match given {
                Some(_) => None,
                None => chat.state().plan_file.clone(),
            };
            let content = given
                .map(str::to_owned)
                .or_else(|| read_plan(file.as_deref()?))
                .ok_or(NO_PLAN)?;
            hooks.plan_permission(id).await.map_err(reason)?;
            let plan = ReconnectPlan {
                content: content.clone(),
                allowed_prompts: judged["allowedPrompts"].clone(),
                source: None,
                options: Vec::new(),
            };
            return match callbacks.plan(request, id, plan).await.map_err(reason)? {
                PlanOutcome::Approved
                    if file
                        .as_deref()
                        .is_some_and(|file| read_plan(file).as_ref() != Some(&content)) =>
                {
                    // The approval already counts. Without this the next call would pass unasked.
                    callbacks.enter_plan(request).map_err(reason)?;
                    Err(PLAN_CHANGED.into())
                }
                PlanOutcome::Approved => Ok(judged.clone()),
                PlanOutcome::Changes(feedback) => {
                    let feedback = feedback.unwrap_or_default();
                    let text = format!("User requested changes to the plan. {feedback}");
                    Err(text.trim().into())
                }
                PlanOutcome::TimedOut => Err(PLAN_TIMED_OUT.into()),
            };
        }
        _ => {}
    }
    let arguments = judged.as_object().cloned().ok_or(UNUSABLE_CALL)?;
    hooks
        .tool_permission(id, &call.name)
        .await
        .map_err(reason)?;
    let key = approval_key_for_tool(&call.name, &arguments);
    let key = shown_key(&key);
    let decision = if from_subagent {
        // The host shows no call of a subagent.
        callbacks
            .approval_without_call(request, id, key, arguments)
            .await
    } else if *judged == call.input {
        callbacks.approval(request, id, key).await
    } else {
        callbacks
            .approval_with_replaced_input(request, id, key, arguments)
            .await
    };
    match decision {
        Ok(()) => Ok(judged.clone()),
        Err(ToolRefusal::Stopped) => Err(DECLINED.into()),
        Err(refusal) => Err(reason(refusal)),
    }
}

fn is_known(name: &str) -> bool {
    name.starts_with("mcp__") || KNOWN_TOOLS.contains(&name)
}

/// The prompt shows the key as the tool's name, so a built-in tool goes without its prefix. It
/// keeps it where an approval for always would otherwise be stored for another tool.
fn shown_key(key: &str) -> &str {
    key.strip_prefix("tool:")
        .filter(|name| normalize_stored_approval_key(name) == key)
        .unwrap_or(key)
}

fn released(input: &ToolInput) -> &Value {
    match input {
        ToolInput::Unchanged(input) | ToolInput::Replaced(input) => input,
    }
}

fn reason(refusal: ToolRefusal) -> String {
    match refusal {
        ToolRefusal::Hook(reason) => reason,
        refusal => refusal.to_string(),
    }
}

impl Turn {
    fn keep_decided(&self, call: &ToolCall, judged: &Value, released: &Result<Value, String>) {
        let Some(id) = call.tool_use_id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        let mut decided = self.decided.lock().unwrap_or_else(PoisonError::into_inner);
        decided.push(Decided {
            id,
            name: call.name.clone(),
            judged: judged.clone(),
            released: released.clone(),
        });
    }

    /// The CLI can send the request with the input the hook released.
    fn take_decided(&self, call: &ToolCall, judged: &Value) -> Option<Result<Value, String>> {
        let mut decided = self.decided.lock().unwrap_or_else(PoisonError::into_inner);
        let place = decided.iter().position(|entry| {
            Some(&entry.id) == call.tool_use_id.as_ref()
                && entry.name == call.name
                && (entry.judged == *judged || entry.released.as_ref() == Ok(judged))
        })?;
        Some(decided.remove(place).released)
    }
}
