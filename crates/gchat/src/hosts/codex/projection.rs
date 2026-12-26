use std::collections::HashMap;

use gobby_core::acp::codex::CodexNotification;
use serde_json::Value;

use crate::turn_output::{TurnEvent, TurnOutput, TurnStreamError};
use crate::ws_turn::{TurnChunk, TurnUsage};

#[derive(Default)]
pub(super) struct Projection {
    messages: HashMap<String, Message>,
    pub(super) usage: Option<TurnUsage>,
    pub(super) context_window: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeltaKind {
    Modern,
    Legacy,
}

#[derive(Default)]
struct Message {
    text: String,
    delta_kind: Option<DeltaKind>,
    complete: bool,
}

impl Projection {
    pub(super) async fn event(
        &mut self,
        event: &CodexNotification,
        output: &mut TurnOutput<'_>,
    ) -> Result<(), TurnStreamError> {
        let params = &event.params;
        match event.method.as_str() {
            "item/agentMessage/delta" | "agent/messageDelta" => {
                if let Some(delta) = params["delta"].as_str() {
                    let kind = if event.method == "item/agentMessage/delta" {
                        DeltaKind::Modern
                    } else {
                        DeltaKind::Legacy
                    };
                    let id = params["itemId"].as_str().unwrap_or_default();
                    let message = self.messages.entry(id.into()).or_default();
                    if !message.complete && message.delta_kind.is_none_or(|old| old == kind) {
                        message.delta_kind = Some(kind);
                        message.text.push_str(delta);
                        emit_text(output, delta.into()).await?;
                    }
                }
            }
            "item/completed" => {
                let item = &params["item"];
                if item["type"] == "agentMessage"
                    && let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str())
                {
                    self.snapshot(id, text, output).await?;
                }
            }
            "response_item" => {
                let item = params.get("item").unwrap_or(params);
                if let Some(text) = assistant_text(item) {
                    let id = item["id"].as_str().unwrap_or_default();
                    self.snapshot(id, &text, output).await?;
                }
            }
            "event_msg" => {
                let item = params.get("payload").unwrap_or(params);
                if item["type"] == "agent_message"
                    && let Some(text) = item["message"].as_str()
                {
                    let id = item["id"].as_str().unwrap_or_default();
                    self.snapshot(id, text, output).await?;
                } else if item["type"] == "token_count" {
                    self.token_count(&item["info"], true);
                }
            }
            "thread/tokenUsage/updated" => self.token_count(&params["tokenUsage"], true),
            "turn/completed" => {
                let turn = &params["turn"];
                self.token_count(&turn["usage"], true);
            }
            _ => {}
        }
        Ok(())
    }

    async fn snapshot(
        &mut self,
        id: &str,
        text: &str,
        output: &mut TurnOutput<'_>,
    ) -> Result<(), TurnStreamError> {
        if id.is_empty() && self.messages.values().any(|message| message.text == text) {
            return Ok(());
        }
        let message = self.messages.entry(id.into()).or_default();
        if let Some(suffix) = text.strip_prefix(message.text.as_str()) {
            emit_text(output, suffix.into()).await?;
            message.text.clear();
            message.text.push_str(text);
            message.complete = true;
        }
        Ok(())
    }

    pub(super) fn token_count(&mut self, info: &Value, prefer: bool) {
        let counts = info
            .get("last")
            .or_else(|| info.get("last_token_usage"))
            .unwrap_or(info);
        let window = number(info, "modelContextWindow", "model_context_window");
        let input = number(counts, "inputTokens", "input_tokens");
        let output = number(counts, "outputTokens", "output_tokens");
        let cached = number(counts, "cachedInputTokens", "cached_input_tokens");
        let total = info.get("total").or_else(|| info.get("total_token_usage"));
        let total_input = total.and_then(|counts| number(counts, "inputTokens", "input_tokens"));
        if prefer || self.context_window.is_none() {
            self.context_window = window.or(self.context_window);
        }
        if input.is_none() && output.is_none() && cached.is_none() && total_input.is_none() {
            return;
        }
        let usage = self.usage.get_or_insert_with(|| TurnUsage {
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            input_tokens: None,
            output_tokens: None,
            total_input_tokens: None,
        });
        for (stored, observed) in [
            (&mut usage.input_tokens, input),
            (&mut usage.output_tokens, output),
            (&mut usage.cache_read_input_tokens, cached),
            (&mut usage.total_input_tokens, total_input),
        ] {
            if prefer || stored.is_none() {
                *stored = observed.or(*stored);
            }
        }
    }
}

pub(super) fn assistant_text(item: &Value) -> Option<String> {
    if item["type"] != "message" || item["role"] != "assistant" {
        return None;
    }
    Some(
        item["content"]
            .as_array()?
            .iter()
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
    )
}

fn number(value: &Value, camel_key: &str, snake_key: &str) -> Option<u64> {
    value[camel_key]
        .as_u64()
        .or_else(|| value[snake_key].as_u64())
}

pub(super) async fn emit_text(
    output: &mut TurnOutput<'_>,
    content: String,
) -> Result<(), TurnStreamError> {
    if !content.is_empty() {
        output
            .event(TurnEvent::Text(TurnChunk {
                content,
                content_blocks: Vec::new(),
            }))
            .await
            .map_err(|_| TurnStreamError::OutputClosed)?;
    }
    Ok(())
}
