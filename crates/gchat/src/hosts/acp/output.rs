use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::acp::{
    AcpEvent, AcpPrompt, ClientError, PreToolCallback, PreToolDecision, PromptInput,
    normalize_available_commands,
};
use serde_json::{Value, json};

use super::{provider_permission_callback, tool_name};
use crate::hosts::interactions::extract_marked_plan;
use crate::hosts::state::Callbacks;
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolResult};
use crate::turn_output::{
    AvailableCommand, SessionUsage, ToolCallEvent, ToolResultEvent, TurnEvent, TurnStreamError,
};
use crate::ws_config::ChatMode;
use crate::ws_reconnect::ReconnectPlan;
use crate::ws_turn::{TurnChunk, TurnCompletion, TurnOutput, TurnRequest, TurnUsage};

pub(super) const AGY_REWRITE_RETRY: &str = "Retry rewritten command";

pub(super) struct PromptContext {
    pub(super) first_prompt: Arc<Mutex<Option<String>>>,
    pub(super) rewrite_guidance: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
pub(super) struct ToolObservations {
    grok: bool,
    agy: bool,
    allowed: Arc<Mutex<HashMap<String, ToolCall>>>,
    rejected: Arc<Mutex<HashSet<String>>>,
    rewrites: Arc<Mutex<Vec<(String, String)>>>,
    agy_announced: HashSet<String>,
    shown: HashSet<String>,
    completed: HashSet<String>,
    suppressed: HashMap<String, Option<ToolCall>>,
}

pub(super) enum StreamFailure {
    Stream(TurnStreamError),
    UnapprovedTool,
}

impl From<TurnStreamError> for StreamFailure {
    fn from(error: TurnStreamError) -> Self {
        Self::Stream(error)
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolObservations {
    pub(super) fn new(provider: &str) -> Self {
        Self {
            grok: provider == "grok",
            agy: provider == "agy",
            ..Self::default()
        }
    }

    pub(super) fn permission(&self, callbacks: Callbacks, turn: String) -> PreToolCallback {
        let callback = provider_permission_callback(callbacks, turn, self.agy);
        let allowed = self.allowed.clone();
        let rejected = self.rejected.clone();
        let rewrites = self.rewrites.clone();
        Arc::new(move |request| {
            let call = request.tool_use_id.as_ref().map(|id| ToolCall {
                name: tool_name(&request.tool_name).to_owned(),
                input: request.tool_input.clone(),
                tool_use_id: Some(id.clone()),
            });
            let callback = callback.clone();
            let allowed = allowed.clone();
            let rejected = rejected.clone();
            let rewrites = rewrites.clone();
            Box::pin(async move {
                let response = callback(request).await?;
                if !matches!(response, Some(PreToolDecision::Allow { .. })) {
                    if let Some(id) = call.and_then(|call| call.tool_use_id) {
                        if let Some(PreToolDecision::Deny {
                            reason: Some(command),
                        }) = &response
                        {
                            lock(&rewrites).push((id.clone(), command.clone()));
                        }
                        lock(&rejected).insert(id);
                    }
                    return Ok(response);
                }
                let deny = Some(PreToolDecision::Deny { reason: None });
                let Some(call) = call else { return Ok(deny) };
                let Some(id) = call.tool_use_id.clone() else {
                    return Ok(deny);
                };
                let mut allowed = lock(&allowed);
                let Entry::Vacant(entry) = allowed.entry(id) else {
                    return Ok(deny);
                };
                entry.insert(call);
                Ok(response)
            })
        })
    }

    async fn observe(
        &mut self,
        data: &Value,
        terminal: bool,
        request: &TurnRequest,
        output: &mut TurnOutput<'_>,
        callbacks: &Callbacks,
    ) -> Result<(), StreamFailure> {
        let Some(id) = data["call_id"].as_str().filter(|id| !id.is_empty()) else {
            return Err(StreamFailure::UnapprovedTool);
        };
        let admitted = lock(&self.allowed).get(id).cloned();
        if self.agy {
            if admitted.is_none() && !terminal && data["agy_preflight"] == true {
                self.agy_announced.insert(id.to_owned());
                return Ok(());
            }
            if admitted.is_none()
                && lock(&self.rejected).contains(id)
                && ((terminal && data["success"] == false)
                    || (!terminal && data["raw_output"].is_null()))
            {
                return Ok(());
            }
            if admitted.is_none() || data["agy_shape_unproved"] == true {
                return Err(StreamFailure::UnapprovedTool);
            }
        }
        let suppressed = self.suppressed.get(id);
        let previous = admitted
            .as_ref()
            .or_else(|| suppressed.and_then(Option::as_ref));
        let mut name = data["tool_name"].as_str().map(tool_name);
        let mut input = &data["tool_input"];
        if self.grok {
            let raw = &data["result"]["raw"];
            let explicit = data.get("reported_tool_name").unwrap_or(&raw["name"]);
            let valid_name = match explicit {
                Value::Null => true,
                Value::String(name) => name.is_empty() || recognized_grok_name(tool_name(name)),
                _ => false,
            };
            if !valid_name {
                return Err(StreamFailure::UnapprovedTool);
            }
            name = data["reported_tool_name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .map(tool_name)
                .filter(|name| {
                    previous.is_some()
                        || suppressed.is_some()
                        || (recognized_grok_name(name) && !read_tool(name))
                })
                .or(name)
                .or_else(|| grok_report_name(raw).as_str().map(tool_name));
            if input.is_null() {
                input = grok_report_input(raw);
            }
            name = match name {
                Some("search_replace") => Some("Edit"),
                Some("run_terminal_command") => Some("Bash"),
                Some("use_tool") => {
                    if input["tool_name"] != "call_tool" {
                        return Err(StreamFailure::UnapprovedTool);
                    }
                    input = &input["tool_input"];
                    if !input["server_name"].is_string()
                        || !input["tool_name"].is_string()
                        || !input["arguments"].is_object()
                    {
                        return Err(StreamFailure::UnapprovedTool);
                    }
                    Some("mcp__gobby__call_tool")
                }
                Some(title)
                    if (previous.is_some() || suppressed.is_some())
                        && !canonical_grok_name(title)
                        && previous.is_none_or(|call| call.name != title) =>
                {
                    None
                }
                name => name,
            };
        }
        let kind = data["tool_kind"].as_str();
        let side_effect = matches!(kind, Some("edit" | "delete" | "move" | "execute"))
            || input.get("command").is_some()
            || matches!(
                name,
                Some("Edit" | "Write" | "NotebookEdit" | "Bash" | "mcp__gobby__call_tool")
            );
        let read = name.filter(|name| read_tool(name));
        let reported_read = self.grok && data["tool_kind"] == "read" && !side_effect;
        let inferred_read = reported_read
            && input["file_path"].is_string()
            && previous.is_none()
            && name.is_none_or(|name| !canonical_grok_name(name));
        if inferred_read && name.is_some() {
            name = Some("Read");
        }
        let read = read.or(inferred_read.then_some("Read"));
        if let Some(suppressed) = suppressed {
            return if !side_effect
                && suppressed
                    .as_ref()
                    .is_none_or(|call| matches_report(call, name, input))
                && (read.is_some() || name.is_none() || reported_read)
            {
                Ok(())
            } else {
                Err(StreamFailure::UnapprovedTool)
            };
        }
        let call = match admitted {
            Some(call) => call,
            None => {
                let Some(name) = read.filter(|_| !terminal && !side_effect) else {
                    if reported_read && !terminal {
                        self.suppressed.insert(id.into(), None);
                        return Ok(());
                    }
                    return Err(StreamFailure::UnapprovedTool);
                };
                let input = input.as_object().cloned().unwrap_or_default();
                let call = ToolCall {
                    name: name.into(),
                    input: Value::Object(input),
                    tool_use_id: Some(id.into()),
                };
                let hooks = callbacks
                    .hooks(&request.request_id)
                    .map_err(|_| TurnStreamError::Internal)?;
                // This gate controls observation of a read that the peer already reported.
                // It cannot send permission or confirm an ask after the effect.
                let gate = hooks.before_tool(call.clone()).await.gate;
                if !matches!(gate, ToolGate::Allow(ToolInput::Unchanged(_))) {
                    self.suppressed.insert(id.into(), Some(call));
                    return Ok(());
                }
                lock(&self.allowed).insert(id.into(), call.clone());
                call
            }
        };
        if (side_effect && read_tool(&call.name))
            || (self.grok
                && match call.name.as_str() {
                    "Edit" | "Write" | "NotebookEdit" => matches!(kind, Some("execute" | "read")),
                    "Bash" => matches!(kind, Some("edit" | "delete" | "move" | "read")),
                    _ => false,
                })
            || !matches_report(&call, name, input)
        {
            return Err(StreamFailure::UnapprovedTool);
        }
        if self.completed.contains(id) {
            return Ok(());
        }
        if self.shown.insert(id.to_owned()) {
            emit(
                output,
                TurnEvent::ToolCall(ToolCallEvent {
                    tool_call_id: id.to_owned(),
                    tool_name: call.name.clone(),
                    server_name: String::new(),
                    arguments: call.input.as_object().cloned().unwrap_or_default(),
                    status: data["tool_status"]
                        .as_str()
                        .filter(|_| !terminal)
                        .map(str::to_owned),
                    tool_kind: data["tool_kind"].as_str().map(str::to_owned),
                    locations: data["locations"].as_array().cloned(),
                    content_blocks: data["content_blocks"].as_array().cloned(),
                    raw_output: field(data, "raw_output"),
                }),
            )
            .await?;
        }
        if terminal {
            self.completed.insert(id.to_owned());
            let success = data["success"].as_bool().unwrap_or(false);
            let response = field(data, "result");
            let hooks = callbacks
                .hooks(&request.request_id)
                .map_err(|_| TurnStreamError::Internal)?;
            drop(
                hooks
                    .after_tool(ToolResult {
                        name: call.name,
                        input: call.input,
                        response: response.clone().unwrap_or(Value::Null),
                        is_error: Some(!success),
                        tool_use_id: Some(id.to_owned()),
                        pending: false,
                        mcp_server: None,
                        mcp_tool: None,
                    })
                    .await,
            );
            emit(
                output,
                TurnEvent::ToolResult(ToolResultEvent {
                    tool_call_id: id.to_owned(),
                    success,
                    result: response,
                    error: (!success).then(|| "Provider tool failed".into()),
                    locations: data["locations"].as_array().cloned(),
                    content_blocks: data["content_blocks"].as_array().cloned(),
                    raw_output: field(data, "raw_output"),
                }),
            )
            .await?;
        }
        Ok(())
    }
}

fn read_tool(name: &str) -> bool {
    matches!(name, "Read" | "Glob" | "Grep" | "Ls" | "Fetch")
}

fn recognized_grok_name(name: &str) -> bool {
    canonical_grok_name(name)
        || matches!(name, "search_replace" | "run_terminal_command" | "use_tool")
}

fn canonical_grok_name(name: &str) -> bool {
    read_tool(name)
        || matches!(
            name,
            "Edit" | "Write" | "NotebookEdit" | "Bash" | "Skill" | "Task"
        )
        || name.starts_with("mcp__")
}

fn matches_report(call: &ToolCall, name: Option<&str>, input: &Value) -> bool {
    name.is_none_or(|name| name == call.name)
        && (input.is_null()
            || input
                .as_object()
                .is_some_and(|input| input.is_empty() || call.input.as_object() == Some(input)))
}

pub(super) fn prompt_input(
    request: &TurnRequest,
    first_prompt: &Mutex<Option<String>>,
    rewrite_guidance: Option<&str>,
) -> PromptInput {
    let system_prompt = lock(first_prompt);
    let context = [
        system_prompt.as_deref(),
        request.injected_context.as_deref(),
        rewrite_guidance,
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    if request.content_blocks.is_empty() {
        let text = if context.is_empty() {
            request.content.clone()
        } else {
            format!("{context}\n\n{}", request.content)
        };
        return PromptInput::Text(text);
    }
    let mut blocks = Vec::new();
    if !context.is_empty() {
        blocks.push(json!({"type": "text", "text": context}));
    }
    if !request.content.is_empty()
        && !request
            .content_blocks
            .iter()
            .any(|block| block["type"] == "text")
    {
        blocks.push(json!({"type": "text", "text": request.content}));
    }
    blocks.extend_from_slice(&request.content_blocks);
    PromptInput::Blocks(blocks)
}

pub(super) fn stream_error(error: ClientError) -> TurnStreamError {
    let status = match &error {
        ClientError::Protocol { code, .. } => u16::try_from(*code).ok(),
        _ => None,
    };
    TurnStreamError::classify(
        status,
        matches!(error, ClientError::Timeout(_)),
        matches!(error, ClientError::Io(_) | ClientError::UnexpectedEof(_)),
    )
}

pub(super) async fn stream(
    mut prompt: AcpPrompt,
    session_id: String,
    request: &TurnRequest,
    output: &mut TurnOutput<'_>,
    callbacks: Callbacks,
    mut tools: ToolObservations,
    context: PromptContext,
) -> Result<TurnCompletion, StreamFailure> {
    let mut delivered = false;
    let mut chunk_seen = false;
    let mut structured_plan = None;
    while let Some(event) = prompt.next().await {
        let event = event.map_err(stream_error)?;
        if !delivered && delivery_proof(&event) {
            *lock(&context.first_prompt) = None;
            callbacks
                .prompt_delivered(&request.request_id)
                .await
                .map_err(|_| TurnStreamError::Internal)?;
            delivered = true;
        }
        match event {
            AcpEvent::Error { code, .. } => {
                return Err(TurnStreamError::classify(
                    code.and_then(|code| u16::try_from(code).ok()),
                    false,
                    false,
                )
                .into());
            }
            AcpEvent::Result { stats } => {
                if tools.agy {
                    let allowed = lock(&tools.allowed);
                    let rejected = lock(&tools.rejected);
                    if tools
                        .agy_announced
                        .iter()
                        .any(|id| !allowed.contains_key(id) && !rejected.contains(id))
                    {
                        return Err(StreamFailure::UnapprovedTool);
                    }
                }
                let rewrites = std::mem::take(&mut *lock(&tools.rewrites));
                let mut commands = Vec::new();
                for (id, command) in rewrites {
                    let safe = prompt.redact_diagnostic(&command) == command;
                    let error = if safe {
                        format!(
                            "Gobby refused the original command. Proposed command: {}. Send \"{AGY_REWRITE_RETRY}\" to request a fresh policy decision.",
                            json!(command)
                        )
                    } else {
                        "Gobby refused the original command. The proposed replacement contains credentials.".to_owned()
                    };
                    emit(
                        output,
                        TurnEvent::ToolResult(ToolResultEvent {
                            tool_call_id: id,
                            success: false,
                            result: None,
                            error: Some(error),
                            locations: None,
                            content_blocks: None,
                            raw_output: None,
                        }),
                    )
                    .await?;
                    if safe {
                        commands.push(command);
                    }
                }
                if !commands.is_empty() {
                    *lock(&context.rewrite_guidance) = Some(format!(
                        "Gobby rejected rewritten shell requests in the previous turn. If the user asks to continue, submit the relevant command from this JSON array as a new tool request for evaluation. Commands: {}",
                        json!(commands)
                    ));
                }
                let plan = structured_plan
                    .or_else(|| extract_marked_plan(&output.text()).map(str::to_owned));
                if let Some(content) = plan.filter(|text| !text.is_empty())
                    && callbacks
                        .hooks(&request.request_id)
                        .ok()
                        .and_then(|hooks| hooks.event_mode())
                        == Some(ChatMode::Plan)
                {
                    let plan = ReconnectPlan {
                        content,
                        allowed_prompts: json!([]),
                        source: None,
                        options: Vec::new(),
                    };
                    callbacks
                        .plan(&request.request_id, &request.request_id, plan)
                        .await
                        .map_err(|_| TurnStreamError::Internal)?;
                }
                return Ok(completion(session_id, tools.shown.len(), &stats));
            }
            AcpEvent::ToolCall(mut data) => {
                let success = if tools.grok {
                    data["success"].as_bool()
                } else {
                    match data["tool_status"].as_str() {
                        Some("completed") => Some(true),
                        Some("error") => Some(false),
                        _ => None,
                    }
                };
                if success.is_some() {
                    data["tool_status"] = Value::Null;
                }
                tools
                    .observe(&data, false, request, output, &callbacks)
                    .await?;
                if let Some(success) = success {
                    data["success"] = success.into();
                    tools
                        .observe(&data, true, request, output, &callbacks)
                        .await?;
                }
            }
            AcpEvent::ToolResult(mut data) => {
                let success = tool_result_success(&data);
                if let Some(success) = success {
                    data["success"] = success.into();
                }
                tools
                    .observe(&data, success.is_some(), request, output, &callbacks)
                    .await?
            }
            AcpEvent::Provider { event_type, data } => {
                if tools.agy && event_type == "current_mode_update" {
                    continue;
                }
                if matches!(event_type.as_str(), "plan_update" | "plan") {
                    structured_plan = plan_text(&data);
                } else if event_type == "tool_update" {
                    if let Some(data) = terminal_grok_update(&data) {
                        tools
                            .observe(&data, true, request, output, &callbacks)
                            .await?;
                    }
                } else if let Some(event) = provider_event(&event_type, &data, chunk_seen) {
                    chunk_seen |= matches!(&event, TurnEvent::Text(_));
                    emit(output, event).await?;
                }
            }
        }
    }
    Err(TurnStreamError::Connection.into())
}

fn grok_terminal_success(status: &str) -> Option<bool> {
    match status {
        "completed" => Some(true),
        "failed" => Some(false),
        _ => None,
    }
}

fn tool_result_success(data: &Value) -> Option<bool> {
    if let Some(status) = data["result"]["raw"]
        .get("status")
        .filter(|status| !status.is_null())
    {
        return status.as_str().and_then(grok_terminal_success);
    }
    match data["tool_status"].as_str() {
        Some("completed") => Some(true),
        Some("error") => Some(false),
        Some(_) => None,
        None => Some(data["success"].as_bool().unwrap_or(false)),
    }
}

fn terminal_grok_update(data: &Value) -> Option<Value> {
    let success = data["status"].as_str().and_then(grok_terminal_success)?;
    Some(json!({
        "call_id": data["toolCallId"],
        "tool_name": grok_report_name(data),
        "reported_tool_name": data["name"],
        "tool_input": grok_report_input(data),
        "tool_kind": data["kind"],
        "locations": data["locations"],
        "content_blocks": data["content_blocks"],
        "raw_output": data["rawOutput"],
        "success": success,
    }))
}

fn grok_report_name(data: &Value) -> &Value {
    data.get("name")
        .filter(|name| name.is_string())
        .unwrap_or(&data["title"])
}

fn grok_report_input(data: &Value) -> &Value {
    data.get("rawInput").unwrap_or(&data["input"])
}

fn field(data: &Value, key: &str) -> Option<Value> {
    data.get(key).filter(|value| !value.is_null()).cloned()
}

fn delivery_proof(event: &AcpEvent) -> bool {
    match event {
        AcpEvent::Result { .. } | AcpEvent::ToolCall(_) | AcpEvent::ToolResult(_) => true,
        AcpEvent::Provider { event_type, data } => {
            event_type == "content_delta"
                || (event_type == "message" && data["role"] == "assistant")
                || (event_type == "tool_update"
                    && data["status"]
                        .as_str()
                        .and_then(grok_terminal_success)
                        .is_some())
        }
        AcpEvent::Error { .. } => false,
    }
}

async fn emit(output: &mut TurnOutput<'_>, event: TurnEvent) -> Result<(), TurnStreamError> {
    output
        .event(event)
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

fn provider_event(kind: &str, data: &Value, chunk_seen: bool) -> Option<TurnEvent> {
    match kind {
        "content_delta" | "message"
            if kind == "content_delta" || (!chunk_seen && data["role"] == "assistant") =>
        {
            let content = data["content"].as_str().unwrap_or_default().to_owned();
            let content_blocks = data["content_blocks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            (!content.is_empty() || !content_blocks.is_empty()).then_some(TurnEvent::Text(
                TurnChunk {
                    content,
                    content_blocks,
                },
            ))
        }
        "thinking_delta" => data["content"]
            .as_str()
            .map(|text| TurnEvent::Thinking(text.to_owned())),
        "session_info_update" => {
            let value = data["session_info"]["updatedAt"]
                .as_str()
                .or_else(|| data["sessionInfo"]["updatedAt"].as_str())
                .or_else(|| data["updatedAt"].as_str());
            Some(TurnEvent::SessionInfo {
                updated_at: value.map_or_else(|| chrono::Utc::now().to_rfc3339(), str::to_owned),
            })
        }
        "current_mode_update" => {
            let mode = data["current_mode_id"]
                .as_str()
                .or_else(|| data["currentModeId"].as_str())?;
            Some(TurnEvent::SessionMode {
                provider_current_mode_id: mode.to_owned(),
                mode: match mode {
                    "plan" => Some(ChatMode::Plan),
                    "act" | "normal" | "accept_edits" => Some(ChatMode::Normal),
                    "yolo" | "bypass" => Some(ChatMode::Bypass),
                    _ => None,
                },
            })
        }
        "usage_update" => Some(TurnEvent::SessionUsage(SessionUsage {
            size: data["size"].as_u64(),
            used: data["used"].as_u64(),
            cost: data["cost"].as_object().cloned(),
        })),
        "available_commands_update" => Some(TurnEvent::AvailableCommands(
            normalize_available_commands(
                data.get("commands").unwrap_or(&data["availableCommands"]),
            )
            .iter()
            .filter_map(|value| {
                Some(AvailableCommand {
                    name: value["name"].as_str()?.to_owned(),
                    description: value["description"].as_str()?.to_owned(),
                    input_hint: value["input"]["hint"].as_str().map(str::to_owned),
                })
            })
            .collect(),
        )),
        _ => None,
    }
}

fn plan_text(data: &Value) -> Option<String> {
    if let Some(entries) = data["entries"].as_array() {
        let lines: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                let text = entry["content"].as_str()?.trim();
                if text.is_empty() {
                    return None;
                }
                Some(
                    match entry["status"].as_str().filter(|status| !status.is_empty()) {
                        Some(status) => format!("- [{status}] {text}"),
                        None => format!("- {text}"),
                    },
                )
            })
            .collect();
        return (!lines.is_empty()).then(|| lines.join("\n"));
    }
    data["content"]
        .as_str()
        .or_else(|| data["plan"].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn completion(session_id: String, tool_calls: usize, stats: &Value) -> TurnCompletion {
    let usage = stats["usage"].as_object().map(|usage| TurnUsage {
        cache_creation_input_tokens: usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64),
        cache_read_input_tokens: usage.get("cache_read_input_tokens").and_then(Value::as_u64),
        input_tokens: usage.get("input_tokens").and_then(Value::as_u64),
        output_tokens: usage.get("output_tokens").and_then(Value::as_u64),
        total_input_tokens: usage.get("total_input_tokens").and_then(Value::as_u64),
    });
    TurnCompletion {
        sdk_session_id: session_id,
        tool_calls_count: tool_calls as u64,
        usage,
        context_window: stats["context_window"].as_u64(),
        duration_ms: stats["duration_ms"].as_u64(),
    }
}
