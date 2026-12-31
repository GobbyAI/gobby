//! Answers to the CLI's hooks and permission requests, under the authority of one turn.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use gobby_core::acp::CallbackError;
use gobby_core::acp::claude::{ClaudeControlCallback, ClaudeControlRequest};
use gobby_core::postgres_pool::FenceCapture;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::timeout;

use super::Chat;
use super::delivery::{Anchor, Delivery};
use super::permissions::{Decided, Source, judge};
use super::ports::{Paged, StagedContext};
use crate::build_compaction_context;
use crate::hosts::state::Callbacks;
use crate::turn_hooks::ToolResult;

const TRANSCRIPT_LIMIT: Duration = Duration::from_secs(2);

pub(super) const TURN_OVER: &str = "This turn is over";
const NOT_AVAILABLE: &str = "The host serves no tools";
const CONTEXT_FAILED: &str = "Session context is unavailable";

/// What the callbacks of the running turn may use. It is gone when the turn ends.
pub(super) struct Turn {
    pub callbacks: Callbacks,
    pub request_id: String,
    /// The daemon's write lease as the turn began. Every commit of the turn runs under it.
    pub lease: FenceCapture,
    /// Context the prompt hook still has to send.
    pub parts: Mutex<Vec<String>>,
    /// The last of these parts is history.
    pub history: bool,
    /// Held while an answer takes from the queue and while the queue is stored.
    pub delivery: AsyncMutex<Delivery<Staged>>,
    /// Context that did not fit a subagent's answer, by agent. It goes with the turn.
    pub rests: AsyncMutex<HashMap<String, Vec<Value>>>,
    /// Decisions a permission request can still take. They end with the turn.
    pub decided: Mutex<Vec<Decided>>,
    /// Session context could not be read, which ends the turn.
    pub failed: Notify,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let entries: usize = self.rests.get_mut().values().map(Vec::len).sum();
        if entries > 0 {
            tracing::warn!(entries, "Context for subagents was dropped with its turn");
        }
    }
}

/// What is left after an answer to the main agent.
pub(super) struct Staged {
    pub context: StagedContext,
    /// How many entries of `ChatState::owed` it took in.
    pub owed: usize,
}

pub(super) fn control(chat: Weak<Chat>) -> ClaudeControlCallback {
    Arc::new(move |request| {
        let chat = chat.upgrade();
        Box::pin(async move {
            let chat = chat.as_deref();
            match request {
                ClaudeControlRequest::Hook(request) => Ok(hook(chat, &request["input"]).await),
                ClaudeControlRequest::Permission(request) => {
                    let input = &request["input"];
                    let judged = judge(chat, Source::Request, &request, input).await;
                    Ok(match judged {
                        Ok(input) => json!({"behavior": "allow", "updatedInput": input}),
                        Err(reason) => json!({"behavior": "deny", "message": reason}),
                    })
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
            let arguments = &input["tool_input"];
            let mut output = json!({"hookEventName": "PreToolUse"});
            match judge(chat, Source::Hook, input, arguments).await {
                Ok(released) => {
                    output["permissionDecision"] = "allow".into();
                    // The CLI can run the call without a permission request.
                    if released != *arguments {
                        output["updatedInput"] = released;
                    }
                }
                Err(reason) => {
                    output["permissionDecision"] = "deny".into();
                    output["permissionDecisionReason"] = reason.into();
                }
            }
            json!({"hookSpecificOutput": output})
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
                "Stop" => chat.stop_hook(&turn, input).await,
                _ => json!({}),
            }
        }
        None => json!({}),
    }
}

/// The subagent a hook runs in, by its id or else by its transcript. Context given to a
/// subagent never reaches the main agent.
pub(super) fn subagent(input: &Value) -> Option<&str> {
    let id = input["agent_id"].as_str().filter(|id| !id.is_empty());
    id.or_else(|| {
        input["transcript_path"].as_str().filter(|path| {
            Path::new(path)
                .components()
                .any(|part| part.as_os_str() == "subagents")
        })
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
    pub(super) fn turn(&self) -> Option<Arc<Turn>> {
        self.state().turn.clone()
    }

    async fn report_transcript(&self, input: &Value) {
        let path = input["transcript_path"].as_str();
        let Some(path) = path.filter(|path| !path.is_empty() && subagent(input).is_none()) else {
            return;
        };
        if std::mem::replace(&mut self.state().transcript_reported, true) {
            return;
        }
        // A tool decision waits for this, and the CLI waits for the decision.
        let session = input["session_id"].as_str().unwrap_or_default();
        let report = self.port.transcript(&self.target, session, Path::new(path));
        if !matches!(timeout(TRANSCRIPT_LIMIT, report).await, Ok(Ok(()))) {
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
        let admitted = id.as_deref().and_then(|id| hooks.admitted_write(id));
        self.note_plan_file(turn, name, &input["tool_input"], admitted)
            .await;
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
        let parts = hooks.after_tool(result).await.take().into_iter().collect();
        let context = match (subagent(input), id) {
            (None, Some(id)) => self
                .page(turn, Anchor::Tool(id), parts)
                .await
                .unwrap_or_default(),
            (agent, _) => self.page_apart(turn, agent, parts).await,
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
                    .plan
                    .session_ref
                    .as_deref()
                    .unwrap_or(&self.target.session_id),
                Some(&self.target.project_id),
                launch.plan.cwd.to_str(),
                Some("claude"),
            )
        }];
        parts.extend(hooks.pre_compact(trigger).await.take());
        // An automatic compaction does not say whether it is a subagent's.
        let context = match subagent(input) {
            None if trigger == "manual" => self
                .page(turn, Anchor::Compaction, parts)
                .await
                .unwrap_or_default(),
            agent => self.page_apart(turn, agent, parts).await,
        };
        answer("PreCompact", context)
    }

    /// Of the CLI's input only `stop_hook_active` goes on: the rest could name what Gobby
    /// alone says about a turn. Queued context waits for the next prompt.
    async fn stop_hook(&self, turn: &Turn, input: &Value) -> Value {
        let Ok(hooks) = turn.callbacks.hooks(&turn.request_id) else {
            return json!({});
        };
        match hooks.may_stop(input["stop_hook_active"] == true).await {
            Ok(context) => {
                let parts = context.take().into_iter().collect();
                answer("Stop", self.page_apart(turn, None, parts).await)
            }
            Err(reason) => {
                let mut held = json!({"decision": "block"});
                if let Some(reason) = reason {
                    held["reason"] = reason.into();
                }
                held
            }
        }
    }

    /// Take what fits one answer. Nothing is stored before Claude has the answer.
    async fn page(
        &self,
        turn: &Turn,
        anchor: Anchor,
        parts: Vec<String>,
    ) -> Result<Option<String>, ()> {
        let mut delivery = turn.delivery.lock().await;
        let latest = delivery.latest();
        let taken = latest.map_or(0, |staged| staged.owed);
        let staged = latest.map(|staged| &staged.context);
        // Only a settled delivery shortens it, under the same lock.
        let owed = self.state().owed.clone();
        let paged = self
            .port
            .page(&self.target, staged, &owed[taken..], parts)
            .await;
        let Ok(paged) = paged else {
            turn.failed.notify_one();
            return Err(());
        };
        let Paged {
            text,
            context,
            waiting,
        } = paged;
        // What the parts left is at the end, and until a commit only the host has it. History
        // is the last part of a prompt and stays owed by itself.
        let history = match waiting.last() {
            Some(entries) if turn.history && matches!(anchor, Anchor::Prompt) => *entries,
            _ => 0,
        };
        let end = context.rest.len();
        let start = end - waiting.iter().sum::<usize>();
        let fresh = context.rest[start..end - history].to_vec();
        // Entries added during the page call stay behind these.
        let place = owed.len();
        let owed = place + fresh.len();
        drop(self.state().owed.splice(place..place, fresh));
        if text.is_some() || matches!(anchor, Anchor::Prompt) {
            delivery.answered(anchor, Staged { context, owed });
        }
        Ok(text)
    }

    /// Fit an answer that takes nothing from the queue, because it goes to a subagent or no
    /// event can prove that the main agent got it. What does not fit follows with the same
    /// subagent's next answer, or else with the main agent's.
    async fn page_apart(
        &self,
        turn: &Turn,
        agent: Option<&str>,
        parts: Vec<String>,
    ) -> Option<String> {
        // Held over the page, so that parallel hooks of one subagent get different pages.
        let mut rests = turn.rests.lock().await;
        let rest = agent.and_then(|agent| rests.get(agent)).cloned();
        let staged = StagedContext {
            stored: Vec::new(),
            rest: rest.unwrap_or_default(),
        };
        if staged.rest.is_empty() && parts.is_empty() {
            return None;
        }
        let paged = self
            .port
            .page(&self.target, Some(&staged), &[], parts)
            .await;
        let Ok(Paged { text, context, .. }) = paged else {
            turn.failed.notify_one();
            return None;
        };
        let rest = context.rest;
        match agent {
            Some(agent) => {
                rests.insert(agent.to_owned(), rest);
            }
            None => self.state().owed.extend(rest),
        }
        text
    }
}
