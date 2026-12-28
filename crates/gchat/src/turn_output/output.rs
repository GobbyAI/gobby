use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use gobby_core::family::websocket::{WsHandlerError, WsSender};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use super::{SessionUsage, ToolCallEvent, ToolResultEvent, TurnEvent, blocks::AssistantBlocks};
use crate::hosts::state::Callbacks;
use crate::turn_hooks::TurnHooks;
use crate::turn_storage::TurnStorage;
use crate::ws_turn::{TurnChunk, TurnCompletion, TurnRequest, TurnSession, send};

/// The ordered output of one provider turn.
pub struct TurnOutput<'a> {
    caller_sink: Option<&'a dyn WsSender>,
    request: &'a TurnRequest,
    session: &'a TurnSession,
    hooks: &'a TurnHooks,
    blocks: AssistantBlocks,
    segments: Vec<AssistantBlocks>,
    storage: Option<Arc<TurnStorage>>,
    pending_write: Option<BoxFut<'static, ()>>,
    callbacks: Option<Callbacks>,
    calls: HashSet<String>,
    early_results: Vec<ToolResultEvent>,
    after_result: bool,
    sent_text: bool,
    streaming: bool,
    disconnected: bool,
}

impl<'a> TurnOutput<'a> {
    pub(crate) fn new(
        caller_sink: Option<&'a dyn WsSender>,
        request: &'a TurnRequest,
        session: &'a TurnSession,
        hooks: &'a TurnHooks,
    ) -> Self {
        Self {
            caller_sink,
            request,
            session,
            hooks,
            blocks: AssistantBlocks::default(),
            calls: HashSet::new(),
            early_results: Vec::new(),
            after_result: false,
            sent_text: false,
            streaming: true,
            disconnected: false,
            segments: Vec::new(),
            storage: None,
            pending_write: None,
            callbacks: None,
        }
    }

    pub(crate) fn set_storage(&mut self, storage: Option<Arc<TurnStorage>>) {
        self.storage = storage;
    }

    pub(crate) async fn settle_write(&mut self) {
        if let Some(write) = &mut self.pending_write {
            // The turn owns this future even when cancellation drops provider polling.
            write.await;
            self.pending_write = None;
        }
    }

    pub(crate) async fn save_segment(&mut self) {
        self.settle_write().await;
        let segment = std::mem::take(&mut self.blocks);
        if let Some(storage) = &self.storage
            && !segment.blocks().is_empty()
        {
            let storage = storage.clone();
            let text = segment.visible_text().to_owned();
            let blocks = segment.blocks().to_vec();
            self.pending_write = Some(Box::pin(async move {
                storage.assistant(text, blocks).await;
            }));
        }
        self.segments.push(segment);
        self.settle_write().await;
    }

    pub fn hooks(&self) -> TurnHooks {
        self.hooks.clone()
    }

    pub(crate) fn text(&self) -> String {
        self.segments
            .iter()
            .chain(std::iter::once(&self.blocks))
            .map(AssistantBlocks::visible_text)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub(crate) fn message_id(&self) -> String {
        self.hooks.notifications().message_id.clone()
    }

    pub(crate) fn bind_callbacks(&mut self, callbacks: Callbacks) {
        self.callbacks = Some(callbacks);
    }

    pub async fn event(&mut self, event: TurnEvent) -> Result<(), WsHandlerError> {
        match event {
            TurnEvent::Text(chunk) => self.chunk(chunk).await,
            TurnEvent::Thinking(content) => {
                self.blocks.append_thinking(&content);
                self.emit("chat_thinking", json!({"content": content}))
                    .await
            }
            TurnEvent::ToolCall(call) => self.call(call).await,
            TurnEvent::ToolResult(result) => self.result(result).await,
            TurnEvent::SessionInfo { updated_at } if !updated_at.is_empty() => {
                self.emit(
                    "session_info",
                    json!({
                        "db_session_id": self.request.target.session_id,
                        "session_ref": self.session.session_ref,
                        "updated_at": updated_at,
                    }),
                )
                .await
            }
            TurnEvent::SessionInfo { .. } => Ok(()),
            TurnEvent::SessionMode {
                provider_current_mode_id,
                mode,
            } => {
                if !mode.is_some_and(|mode| {
                    self.callbacks.as_ref().is_some_and(|callbacks| {
                        callbacks.provider_mode(
                            &self.request.request_id,
                            mode,
                            &provider_current_mode_id,
                        )
                    })
                }) {
                    tracing::debug!("Ignoring unavailable chat provider mode change");
                }
                let available = self
                    .hooks
                    .with_notifications(|state, notifications| notifications.has_recipients(state));
                self.check_delivery(available)
            }
            TurnEvent::SessionUsage(usage) => self.usage(usage).await,
            TurnEvent::AvailableCommands(commands) => {
                let commands: Vec<_> = commands
                    .into_iter()
                    .map(|command| {
                        let mut value =
                            json!({"name": command.name, "description": command.description});
                        if let Some(hint) = command.input_hint {
                            value["input"] = json!({"hint": hint});
                        }
                        value
                    })
                    .collect();
                self.emit(
                    "session_available_commands",
                    json!({"available_commands": commands}),
                )
                .await
            }
        }
    }

    pub async fn chunk(&mut self, mut chunk: TurnChunk) -> Result<(), WsHandlerError> {
        if self.hooks.notifications().split_if_approved() {
            self.save_segment().await;
            self.sent_text = false;
            self.after_result = false;
        }
        if std::mem::take(&mut self.after_result) && self.sent_text {
            chunk.content.insert_str(0, "\n\n");
        }
        self.sent_text |= !chunk.content.trim().is_empty();
        self.blocks.append_text(&chunk.content);
        self.blocks.append_blocks(&chunk.content_blocks);
        self.emit(
            "chat_stream",
            json!({
                "content": chunk.content, "content_blocks": chunk.content_blocks, "done": false,
            }),
        )
        .await
    }

    async fn usage(&mut self, usage: SessionUsage) -> Result<(), WsHandlerError> {
        let mut fields = json!({
            "session_id": self.request.target.session_id,
            "project_id": self.request.target.project_id,
            "updated_at": Utc::now().to_rfc3339(),
            "context_usage_source": "acp",
            "context_usage_confidence": "reported",
        });
        if let Some(size) = usage.size {
            fields["context_window"] = json!(size);
        }
        if let Some(used) = usage.used {
            fields["context_used_tokens"] = json!(used);
        }
        if let (Some(size), Some(used)) = (usage.size.filter(|&size| size > 0), usage.used) {
            fields["context_usage_ratio"] = json!(used.min(size) as f64 / size as f64);
        }
        if let Some(cost) = usage.cost {
            fields["cost"] = json!(cost);
        }
        if let Some(model) = self.hooks.live_model() {
            fields["model"] = json!(model);
        }
        self.emit("session_usage_updated", fields).await
    }

    async fn call(&mut self, call: ToolCallEvent) -> Result<(), WsHandlerError> {
        let approval = self.hooks.notifications().take_approval(&call.tool_call_id);
        if let Some(id) = approval {
            self.emit(
                "tool_status",
                json!({
                    "tool_call_id": id, "status": "calling", "tool_name": call.tool_name,
                    "server_name": call.server_name, "arguments": call.arguments,
                }),
            )
            .await?;
        }
        self.blocks.append_tool_call(&call);
        self.emit(
            "tool_status",
            json!({
                "tool_call_id": call.tool_call_id,
                "status": call.display_status(),
                "tool_name": call.tool_name,
                "server_name": call.server_name,
                "arguments": call.arguments,
                "tool_kind": call.tool_kind,
                "locations": call.locations,
                "content_blocks": call.content_blocks,
                "raw_output": call.raw_output,
            }),
        )
        .await?;
        if let Some(index) = self
            .early_results
            .iter()
            .position(|event| event.tool_call_id == call.tool_call_id)
        {
            let result = self.early_results.remove(index);
            self.emit_result(&result).await?;
        } else {
            self.calls.insert(call.tool_call_id);
        }
        Ok(())
    }

    async fn result(&mut self, result: ToolResultEvent) -> Result<(), WsHandlerError> {
        self.after_result = true;
        if self.calls.remove(&result.tool_call_id) {
            return self.emit_result(&result).await;
        }
        if let Some(previous) = self
            .early_results
            .iter_mut()
            .find(|event| event.tool_call_id == result.tool_call_id)
        {
            *previous = result;
        } else {
            self.early_results.push(result);
        }
        Ok(())
    }

    async fn emit_result(&mut self, result: &ToolResultEvent) -> Result<(), WsHandlerError> {
        self.blocks.complete_tool_call(result);
        self.emit(
            "tool_status",
            json!({
                "tool_call_id": result.tool_call_id,
                "status": if result.success { "completed" } else { "error" },
                "result": result.result,
                "error": result.error,
                "locations": result.locations,
                "content_blocks": result.content_blocks,
                "raw_output": result.raw_output,
            }),
        )
        .await
    }

    pub(crate) async fn flush_final_segment(&mut self) -> Result<(), WsHandlerError> {
        for result in std::mem::take(&mut self.early_results) {
            let call = ToolCallEvent {
                tool_call_id: result.tool_call_id.clone(),
                tool_name: "unknown".into(),
                server_name: "unknown".into(),
                arguments: Map::new(),
                status: None,
                tool_kind: None,
                locations: None,
                content_blocks: None,
                raw_output: None,
            };
            self.blocks.append_tool_call(&call);
            self.emit("tool_status", json!({
                "tool_call_id": call.tool_call_id, "status": "calling",
                "tool_name": call.tool_name, "server_name": call.server_name, "arguments": call.arguments,
            })).await?;
            self.emit_result(&result).await?;
        }
        self.save_segment().await;
        Ok(())
    }

    pub(crate) fn end_stream(&mut self) -> bool {
        self.streaming = false;
        self.disconnected
    }

    pub(crate) async fn done(
        &mut self,
        completion: &TurnCompletion,
        sdk_id: Option<&str>,
    ) -> Result<(), WsHandlerError> {
        let mut fields =
            json!({"content": "", "done": true, "tool_calls_count": completion.tool_calls_count});
        if !self.session.session_ref.is_empty() {
            fields["session_ref"] = json!(self.session.session_ref);
        }
        if let Some(sdk_id) = sdk_id {
            fields["sdk_session_id"] = json!(sdk_id);
        }
        if let Some(window) = completion.context_window {
            fields["context_window"] = json!(window);
        }
        if let Some(usage) = &completion.usage
            && (usage.total_input_tokens.is_some() || usage.input_tokens.is_some())
        {
            fields["usage"] = json!(usage);
        }
        self.emit("chat_stream", fields).await
    }

    async fn emit(&mut self, kind: &str, fields: Value) -> Result<(), WsHandlerError> {
        if let Some(sink) = self.caller_sink {
            let frame = self.hooks.notifications().frame(kind, fields);
            return send(sink, frame).await;
        }
        let available = self.hooks.with_notifications(|state, notifications| {
            notifications.notify(state, || notifications.frame(kind, fields))
        });
        self.check_delivery(available)
    }

    fn check_delivery(&mut self, available: bool) -> Result<(), WsHandlerError> {
        if self.streaming && !available {
            self.disconnected = true;
            Err(WsHandlerError)
        } else {
            Ok(())
        }
    }
}
