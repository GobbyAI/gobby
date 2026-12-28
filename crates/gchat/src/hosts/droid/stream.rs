use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use gobby_core::acp::prompt_idle_timeout;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::super::Callbacks;
use super::permissions::{self, Decision, Execution};
use super::transport::Connection;
use super::wire;
use crate::turn_hooks::ToolCall;
use crate::turn_output::{
    SessionUsage, ToolCallEvent, ToolResultEvent, TurnEvent, TurnOutput, TurnStreamError,
};
use crate::ws_turn::{TurnChunk, TurnCompletion, TurnUsage};

const INTERRUPT_LIMIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Observed {
    approved: HashMap<String, ToolCall>,
    called: HashMap<String, ToolCall>,
    completed: HashSet<String>,
    usage: Option<TurnUsage>,
}

pub(super) async fn read_turn(
    connection: &mut Connection,
    cwd: &Path,
    request_id: &str,
    message_id: &str,
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
) -> Result<TurnCompletion, TurnStreamError> {
    let idle_limit = prompt_idle_timeout(
        None,
        std::env::var_os("GOBBY_DROID_ACP_PROMPT_TIMEOUT_SECONDS").as_deref(),
    );
    let mut deadline = Instant::now() + idle_limit;
    let mut observed = Observed::default();
    let mut acknowledged = false;
    loop {
        let frame = connection.receive(deadline).await?;
        let progress = if wire::result(&frame, message_id)?.is_some() {
            !std::mem::replace(&mut acknowledged, true)
        } else if frame["type"] == "request" && frame["method"] == "droid.request_permission" {
            observed
                .permission(connection, &frame, cwd, request_id, callbacks)
                .await?;
            true
        } else if let Some(payload) = notification(&frame, &connection.sdk_session) {
            if idle(payload) {
                if acknowledged {
                    return Ok(observed.finish(connection));
                }
                continue;
            }
            observed
                .event(payload, cwd, request_id, output, callbacks)
                .await?
        } else if frame.get("jsonrpc").is_none() {
            match frame["type"].as_str() {
                Some("result") => {
                    if let Some(event) = observed.usage(&frame["usage"]) {
                        emit(output, event).await?;
                        return Ok(observed.finish(connection));
                    }
                    false
                }
                Some("error") => return Err(wire::provider_error(&frame)),
                // This older fixture format has no correlated permission reply channel.
                Some("permission_request") => return Err(TurnStreamError::Internal),
                Some("message") => legacy_message(&frame["message"], output).await?,
                _ => false,
            }
        } else {
            false
        };
        if progress {
            deadline = Instant::now() + idle_limit;
        }
    }
}

impl Observed {
    fn finish(self, connection: &mut Connection) -> TurnCompletion {
        connection.active = false;
        TurnCompletion {
            sdk_session_id: connection.sdk_session.clone(),
            tool_calls_count: self.called.len() as u64,
            usage: self.usage,
            context_window: None,
            duration_ms: None,
        }
    }

    async fn permission(
        &mut self,
        connection: &mut Connection,
        frame: &Value,
        cwd: &Path,
        turn: &str,
        callbacks: &Callbacks,
    ) -> Result<(), TurnStreamError> {
        let id = &frame["id"];
        if !wire::valid_envelope(frame) || !(id.is_number() || wire::nonempty(id).is_some()) {
            return Err(TurnStreamError::Internal);
        }
        connection.pending_permission = Some(id.clone());
        let params = &frame["params"];
        if let Some(tools) = params["toolUses"].as_array() {
            for tool in tools {
                if let Some(id) = wire::nonempty(&tool["toolUse"]["id"]) {
                    self.approved.remove(id);
                }
            }
        }
        if let Some(batch) = permissions::batch(params, cwd) {
            let Ok(hooks) = callbacks.hooks(turn) else {
                return reply_permission(connection, "cancel").await;
            };
            let mut decisions = Vec::with_capacity(batch.len());
            let mut batch_modes = Vec::new();
            for execution in &batch {
                if batch.len() > 1 {
                    batch_modes.push(hooks.mode());
                }
                decisions.push(execution.gate(&hooks).await);
            }
            let Some(decisions) = decisions.into_iter().collect::<Option<Vec<_>>>() else {
                return reply_permission(connection, "cancel").await;
            };
            for (execution, decision) in batch.iter().zip(decisions) {
                if !execution.resolve(callbacks, turn, decision).await {
                    return reply_permission(connection, "cancel").await;
                }
            }
            if !batch_modes.is_empty() {
                let current = hooks.mode();
                if !matches!(current, Some((_, false)))
                    || batch_modes.into_iter().any(|mode| mode != current)
                {
                    return reply_permission(connection, "cancel").await;
                }
            }
            reply_permission(connection, "proceed_once").await?;
            self.approved.extend(
                batch
                    .into_iter()
                    .map(|execution| (execution.id, execution.call)),
            );
            Ok(())
        } else {
            reply_permission(connection, "cancel").await
        }
    }

    async fn event(
        &mut self,
        payload: &Value,
        cwd: &Path,
        turn: &str,
        output: &mut TurnOutput<'_>,
        callbacks: &Callbacks,
    ) -> Result<bool, TurnStreamError> {
        let event = match payload["type"].as_str() {
            Some("assistant_text_delta") => payload["textDelta"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(|text| {
                    TurnEvent::Text(TurnChunk {
                        content: text.to_owned(),
                        content_blocks: Vec::new(),
                    })
                }),
            Some("thinking_text_delta") => payload["textDelta"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(|text| TurnEvent::Thinking(text.to_owned())),
            Some("tool_call") => {
                self.tool_call(&payload["toolUse"], cwd, turn, callbacks)
                    .await?
            }
            Some("tool_result") => self.tool_result(payload),
            Some("session_token_usage_changed") => self.usage(&payload["tokenUsage"]),
            Some("error") => {
                return Err(wire::provider_error(
                    payload.get("error").unwrap_or(payload),
                ));
            }
            _ => None,
        };
        if let Some(event) = event {
            emit(output, event).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn tool_call(
        &mut self,
        tool: &Value,
        cwd: &Path,
        turn: &str,
        callbacks: &Callbacks,
    ) -> Result<Option<TurnEvent>, TurnStreamError> {
        let execution = Execution::decode(tool, cwd).ok_or(TurnStreamError::Internal)?;
        if let Some(previous) = self.called.get(&execution.id) {
            return if previous == &execution.call {
                Ok(None)
            } else {
                Err(TurnStreamError::Internal)
            };
        }
        let allowed = if let Some(approved) = self.approved.remove(&execution.id) {
            approved == execution.call
        } else if execution.writes {
            false
        } else {
            let hooks = callbacks
                .hooks(turn)
                .map_err(|_| TurnStreamError::Internal)?;
            matches!(execution.gate(&hooks).await, Some(Decision::Allow))
        };
        if !allowed {
            return Err(TurnStreamError::Internal);
        }
        let server_name = execution
            .call
            .name
            .strip_prefix("mcp__")
            .and_then(|name| name.split_once("__"))
            .map_or("droid", |(server, _)| server)
            .to_owned();
        let arguments = execution
            .call
            .input
            .as_object()
            .cloned()
            .ok_or(TurnStreamError::Internal)?;
        let event = ToolCallEvent {
            tool_call_id: execution.id.clone(),
            tool_name: execution.call.name.clone(),
            server_name,
            arguments,
            status: None,
            tool_kind: None,
            locations: None,
            content_blocks: None,
            raw_output: None,
        };
        self.called.insert(execution.id, execution.call);
        Ok(Some(TurnEvent::ToolCall(event)))
    }

    fn tool_result(&mut self, payload: &Value) -> Option<TurnEvent> {
        let id = wire::nonempty(&payload["toolUseId"])
            .or_else(|| wire::nonempty(&payload["tool_use_id"]))?;
        let failed = payload
            .get("isError")
            .or_else(|| payload.get("is_error"))?
            .as_bool()?;
        if !self.called.contains_key(id) || !self.completed.insert(id.to_owned()) {
            return None;
        }
        Some(TurnEvent::ToolResult(ToolResultEvent {
            tool_call_id: id.to_owned(),
            success: !failed,
            result: (!failed).then(|| payload.get("content").cloned()).flatten(),
            error: failed.then(|| "Droid tool failed".into()),
            locations: None,
            content_blocks: None,
            raw_output: None,
        }))
    }

    fn usage(&mut self, usage: &Value) -> Option<TurnEvent> {
        let input_tokens = usage["inputTokens"].as_u64();
        let output_tokens = usage["outputTokens"].as_u64();
        let cache_read_input_tokens = usage["cacheReadTokens"].as_u64();
        let cache_creation_input_tokens = usage["cacheCreationTokens"].as_u64();
        let used = [
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        ]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add)?;
        self.usage = Some(TurnUsage {
            input_tokens,
            output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
            total_input_tokens: None,
        });
        Some(TurnEvent::SessionUsage(SessionUsage {
            size: None,
            used: Some(used),
            cost: None,
        }))
    }
}

async fn emit(output: &mut TurnOutput<'_>, event: TurnEvent) -> Result<(), TurnStreamError> {
    output
        .event(event)
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

async fn legacy_message(
    message: &Value,
    output: &mut TurnOutput<'_>,
) -> Result<bool, TurnStreamError> {
    if message["role"] != "assistant" {
        return Ok(false);
    }
    let Some(blocks) = message["content"].as_array() else {
        return Ok(false);
    };
    let mut progress = false;
    for block in blocks {
        if matches!(block["type"].as_str(), Some("tool_use" | "tool_result")) {
            return Err(TurnStreamError::Internal);
        }
        if block["type"] == "text"
            && let Some(text) = wire::nonempty(&block["text"])
        {
            emit(
                output,
                TurnEvent::Text(TurnChunk {
                    content: text.to_owned(),
                    content_blocks: Vec::new(),
                }),
            )
            .await?;
            progress = true;
        }
    }
    Ok(progress)
}

fn notification<'a>(frame: &'a Value, sdk_session: &str) -> Option<&'a Value> {
    if !wire::valid_envelope(frame)
        || frame["type"] != "notification"
        || frame["method"] != "droid.session_notification"
    {
        return None;
    }
    let payload = &frame["params"]["notification"];
    if let Some(session) = payload
        .get("sessionId")
        .or_else(|| frame["params"].get("sessionId"))
        && session.as_str() != Some(sdk_session)
    {
        return None;
    }
    payload.is_object().then_some(payload)
}

fn idle(payload: &Value) -> bool {
    payload["type"] == "droid_working_state_changed" && payload["newState"] == "idle"
}

async fn reply_permission(
    connection: &mut Connection,
    option: &str,
) -> Result<(), TurnStreamError> {
    let id = connection
        .pending_permission
        .as_ref()
        .ok_or(TurnStreamError::Internal)?;
    connection
        .send(wire::response(id, json!({"selectedOption":option})))
        .await?;
    connection.pending_permission = None;
    Ok(())
}

pub(super) async fn interrupt(connection: &mut Connection) -> Result<(), TurnStreamError> {
    if connection.writing {
        return Err(TurnStreamError::Connection);
    }
    let deadline = Instant::now() + INTERRUPT_LIMIT;
    timeout_at(deadline, async {
        if connection.pending_permission.is_some() {
            reply_permission(connection, "cancel").await?;
        }
        let id = connection.next_id("interrupt");
        connection
            .send(wire::request(&id, "droid.interrupt_session", json!({})))
            .await?;
        let mut ack = false;
        let mut old_idle = false;
        while !(ack && old_idle) {
            let frame = connection.receive(deadline).await?;
            if let Some(result) = wire::result(&frame, &id)? {
                if result.as_object().is_none_or(|object| !object.is_empty()) {
                    return Err(TurnStreamError::Internal);
                }
                ack = true;
            } else if notification(&frame, &connection.sdk_session).is_some_and(idle) {
                old_idle = true;
            }
        }
        connection.active = false;
        Ok(())
    })
    .await
    .map_err(|_| TurnStreamError::Timeout)?
}
