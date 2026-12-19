//! Synchronous browser interaction after an admitted hook's adapter and rule pass.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const MAX_PENDING_PER_SESSION: usize = 3;
const ASK_USER_QUESTION: &str = "AskUserQuestion";

/// Normalized provider hook kinds that can use the hold-open gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    BeforeTool,
    Permission,
    AfterTool,
    AskUser,
}

/// The session row already proven by ingress, with its persisted session type.
#[derive(Clone, Copy, Debug)]
pub struct Session {
    pub id: Uuid,
    pub web_chat: bool,
}

/// Inputs from ingress after session and machine admission and adapter evaluation.
pub struct Delivery<'a> {
    /// The epoch already admitted by ingress.
    pub scope: EpochScope,
    pub session: Option<Session>,
    pub hook: Hook,
    pub source: &'a str,
    pub input: &'a Value,
    pub adapter_denied: bool,
}

/// One interaction to create and resolve. For a tool, publish the pending status
/// before waiting. Service failures propagate to the caller.
pub enum Interaction<'a> {
    Tool {
        name: &'a str,
        arguments: &'a Map<String, Value>,
    },
    Question {
        question: &'a Value,
    },
}

/// Side effects owned by the approval, browser interaction and communications services.
pub trait Host: Sync {
    /// Match the exact tool and arguments against the session, guarded project
    /// metadata, and active global rules using the shared approval policy.
    fn auto_approve<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<bool>>;

    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>>;

    /// Create, publish to the session's authorized viewers, and await the answer.
    /// Fail if the interaction cannot be stored or awaited. Publishing is best effort.
    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>>;

    /// Union the exact normalized approval key into the session's stored rules.
    fn remember_approval<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<()>>;

    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>>;
}

/// Run after adapter evaluation and before selecting the response and receipt.
/// The caller must fail closed on an error. A denied adapter result remains final.
pub async fn apply(host: &dyn Host, delivery: Delivery<'_>) -> anyhow::Result<Option<Value>> {
    let Delivery {
        scope,
        session,
        hook,
        source,
        input,
        adapter_denied,
    } = delivery;
    let Some(session) = session else {
        return Ok(None);
    };
    if adapter_denied && hook != Hook::AfterTool {
        return Ok(None);
    }
    if scope != EpochScope::Local {
        anyhow::ensure!(
            !session.web_chat || !matches!(hook, Hook::BeforeTool | Hook::AskUser),
            "web-chat hold-open requires local hook admission"
        );
        return Ok(None);
    }

    if session.web_chat {
        return match hook {
            Hook::BeforeTool => before_tool(host, session.id, source, input).await.map(Some),
            Hook::AskUser => ask_user(host, session.id, source, input).await.map(Some),
            Hook::Permission | Hook::AfterTool => Ok(None),
        };
    }

    if source != "claude"
        || input["tool_name"].as_str() != Some(ASK_USER_QUESTION)
        || !matches!(hook, Hook::Permission | Hook::AfterTool)
    {
        return Ok(None);
    }
    let empty = Map::new();
    let arguments = match input.get("tool_input").or_else(|| input.get("arguments")) {
        Some(Value::Object(arguments)) => arguments,
        Some(_) => return Ok(None),
        None => &empty,
    };
    let call_id = input["tool_use_id"].as_str().unwrap_or_default();
    let result = host
        .terminal_question(session.id, hook, call_id, arguments)
        .await;
    if hook == Hook::AfterTool {
        // Settlement is best effort and cannot change a completed tool's result.
        if result.is_err() {
            tracing::warn!("failed to settle terminal question after hook");
        }
        return Ok(None);
    }
    result
}

async fn before_tool(
    host: &dyn Host,
    session: Uuid,
    source: &str,
    input: &Value,
) -> anyhow::Result<Value> {
    let tool = input["tool_name"].as_str().unwrap_or_default();
    let empty = Map::new();
    let arguments = input["arguments"].as_object().unwrap_or(&empty);
    if !tool.is_empty() && host.auto_approve(session, tool, arguments).await? {
        return Ok(json!({"decision": "approve"}));
    }
    if host.pending_count(session).await? >= MAX_PENDING_PER_SESSION {
        return Ok(json!({"decision": "deny", "reason": "too_many_pending"}));
    }
    let result = host
        .resolve(
            session,
            source,
            Interaction::Tool {
                name: tool,
                arguments,
            },
        )
        .await?;
    let decision = match result["decision"].as_str() {
        Some("approve_always") if !tool.is_empty() => {
            host.remember_approval(session, tool, arguments).await?;
            "approve"
        }
        Some("approve") => "approve",
        _ => "deny",
    };
    Ok(json!({"decision": decision}))
}

async fn ask_user(
    host: &dyn Host,
    session: Uuid,
    source: &str,
    input: &Value,
) -> anyhow::Result<Value> {
    let empty_question = Value::from("");
    let question = input.get("question").unwrap_or(&empty_question);
    let result = host
        .resolve(session, source, Interaction::Question { question })
        .await?;
    let empty_answers = Value::Object(Map::new());
    let answers = result
        .pointer("/response/answers")
        .unwrap_or(&empty_answers);
    Ok(json!({"additionalContext": answers}))
}

#[cfg(test)]
mod tests;
