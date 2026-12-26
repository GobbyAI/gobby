use std::collections::HashMap;
use std::convert::Infallible;

use gobby_core::acp::codex::CodexNotification;
use gobby_sessions::transcripts::codex_items::normalize_command_execution;
use serde_json::{Map, Value, json};

use super::approval_input::{self, identifier};
use super::approvals::Active;
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolResult, TurnHooks};
use crate::turn_output::{ToolCallEvent, ToolResultEvent, TurnEvent, TurnOutput, TurnStreamError};

const MAX_ITEMS: usize = 256;

#[derive(Default)]
pub(super) struct Tools {
    items: HashMap<String, Item>,
    fallback_results: HashMap<String, Value>,
    pub(super) count: u64,
}

enum Item {
    Started(ToolCall),
    Finished,
}

pub(super) enum Outcome {
    Continue,
    Refused,
}

impl Tools {
    pub(super) async fn event(
        &mut self,
        event: &CodexNotification,
        approvals: &Active<'_>,
        hooks: &TurnHooks,
        output: &mut TurnOutput<'_>,
    ) -> Result<Outcome, TurnStreamError> {
        match event.method.as_str() {
            "item/started" | "item/completed" => {
                let item = &event.params["item"];
                self.modern(
                    item,
                    event.method == "item/completed",
                    approvals,
                    hooks,
                    output,
                )
                .await
            }
            "response_item" => {
                let item = event.params.get("item").unwrap_or(&event.params);
                self.record_raw_result(item);
                Ok(Outcome::Continue)
            }
            _ => Ok(Outcome::Continue),
        }
    }

    fn record_raw_result(&mut self, item: &Value) {
        if matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) && let Some(id) = identifier(&item["call_id"])
            && matches!(self.items.get(id), Some(Item::Started(_)))
        {
            self.fallback_results
                .entry(id.into())
                .or_insert_with(|| item.clone());
        }
    }

    pub(super) async fn recover_transcript(
        &mut self,
        records: &[Value],
        approvals: &Active<'_>,
        hooks: &TurnHooks,
        output: &mut TurnOutput<'_>,
    ) -> Result<Outcome, TurnStreamError> {
        for record in records {
            let payload = &record["payload"];
            if record["type"] == "response_item" {
                self.record_raw_result(payload);
                continue;
            }
            if record["type"] != "event_msg" || payload["type"] != "item_completed" {
                continue;
            }
            let item = &payload["item"];
            let Some(id) = identifier(&item["id"]) else {
                continue;
            };
            let Some(command) = normalize_command_execution(item) else {
                continue;
            };
            let status = match item["status"].as_str() {
                Some("completed") => "completed",
                _ => "failed",
            };
            let modern = json!({
                "type": "commandExecution", "id": id, "command": command.command,
                "cwd": command.cwd, "exitCode": command.exit_code,
                "aggregatedOutput": command.output, "status": status,
            });
            if let Outcome::Refused = self.modern(&modern, true, approvals, hooks, output).await? {
                return Ok(Outcome::Refused);
            }
        }
        Ok(Outcome::Continue)
    }

    pub(super) async fn finish_fallbacks(
        &mut self,
        hooks: &TurnHooks,
        output: &mut TurnOutput<'_>,
    ) -> Result<(), TurnStreamError> {
        for (id, result) in std::mem::take(&mut self.fallback_results) {
            if let Some(Item::Started(call)) = self.items.get(&id) {
                let failed = result["is_error"].as_bool().unwrap_or(false);
                self.finish(
                    &id,
                    call.clone(),
                    result["output"].clone(),
                    failed,
                    hooks,
                    output,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn modern(
        &mut self,
        item: &Value,
        complete: bool,
        approvals: &Active<'_>,
        hooks: &TurnHooks,
        output: &mut TurnOutput<'_>,
    ) -> Result<Outcome, TurnStreamError> {
        let kind = item["type"].as_str().unwrap_or_default();
        if !matches!(
            kind,
            "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall"
        ) {
            return Ok(Outcome::Continue);
        }
        let Some(id) = identifier(&item["id"]) else {
            return Ok(Outcome::Refused);
        };
        if matches!(self.items.get(id), Some(Item::Finished)) {
            return Ok(Outcome::Continue);
        }
        // A file-change start can be the preview used by the approval request.
        if kind == "fileChange" && !complete && approvals.allowed(id).is_none() {
            return Ok(Outcome::Continue);
        }
        let Some(call) = reported_call(item, kind, id) else {
            return refuse(id, kind, output).await;
        };
        if let Some(Item::Started(previous)) = self.items.get(id) {
            if previous != &call {
                return refuse(id, &call.name, output).await;
            }
        } else {
            let allowed = match approvals.allowed(id) {
                Some(approved) => same_call(&approved, &call),
                None if kind == "mcpToolCall" && approvals.take_mcp_grant(&call) => true,
                None => match hooks.before_tool(call.clone()).await.gate {
                    ToolGate::Allow(ToolInput::Unchanged(input)) => input == call.input,
                    ToolGate::Ask(_) if !complete => return Ok(Outcome::Continue),
                    _ => false,
                },
            };
            if !allowed || self.items.len() >= MAX_ITEMS {
                return refuse(id, &call.name, output).await;
            }
            let arguments = call.input.as_object().cloned().unwrap_or_default();
            emit(
                output,
                TurnEvent::ToolCall(call_event(id, &call.name, arguments)),
            )
            .await?;
            self.items.insert(id.into(), Item::Started(call.clone()));
            self.count += 1;
        }
        if complete {
            let failed = match kind {
                "commandExecution" => {
                    item["status"].as_str() != Some("completed")
                        || item["exitCode"].as_i64() != Some(0)
                }
                _ => item["status"].as_str() != Some("completed"),
            };
            let response = match kind {
                "commandExecution" => {
                    json!({"output":item["aggregatedOutput"],"exitCode":item["exitCode"],"status":item["status"]})
                }
                _ => item
                    .get("result")
                    .or_else(|| item.get("output"))
                    .cloned()
                    .unwrap_or(Value::Null),
            };
            self.finish(id, call, response, failed, hooks, output)
                .await?;
        }
        Ok(Outcome::Continue)
    }

    async fn finish(
        &mut self,
        id: &str,
        call: ToolCall,
        result: Value,
        failed: bool,
        hooks: &TurnHooks,
        output: &mut TurnOutput<'_>,
    ) -> Result<(), TurnStreamError> {
        let mcp = call.name.starts_with("mcp__");
        let server = mcp
            .then(|| call.input["server_name"].as_str().map(str::to_owned))
            .flatten();
        let tool = mcp
            .then(|| call.input["tool_name"].as_str().map(str::to_owned))
            .flatten();
        let _context = hooks
            .after_tool(ToolResult {
                name: call.name,
                input: call.input,
                response: result.clone(),
                is_error: Some(failed),
                tool_use_id: Some(id.into()),
                pending: false,
                mcp_server: server,
                mcp_tool: tool,
            })
            .await;
        self.items.insert(id.into(), Item::Finished);
        self.fallback_results.remove(id);
        emit(
            output,
            TurnEvent::ToolResult(result_event(
                id,
                Some(result),
                failed.then_some("Codex reported a tool failure"),
            )),
        )
        .await
    }
}

fn reported_call(item: &Value, kind: &str, id: &str) -> Option<ToolCall> {
    let item = match kind {
        "commandExecution" => {
            json!({"type":kind,"id":id,"command":item["command"].as_str()?,"cwd":item["cwd"]})
        }
        "fileChange" => {
            return Some(approval_input::file_change(&json!({"itemId":id}), item)?.call);
        }
        "mcpToolCall" => {
            return approval_input::mcp_call(
                identifier(&item["server"])?,
                identifier(&item["tool"])?,
                item.get("arguments")?,
                id,
            );
        }
        _ => item.clone(),
    };
    ToolCall::from_codex_item(
        item.as_object()?,
        &[],
        |_| Ok::<(), Infallible>(()),
        |_| None,
        Some(id.into()),
    )
    .ok()
}

fn same_call(approved: &ToolCall, reported: &ToolCall) -> bool {
    if approved.name == "Bash" && reported.name == "Bash" {
        let approved_cwd = approved.input["cwd"].as_str().unwrap_or(".");
        let reported_cwd = reported.input["cwd"].as_str().unwrap_or(".");
        return approved_cwd == reported_cwd
            && approved.input["command"] == reported.input["command"];
    }
    approved.name == reported.name && approved.input == reported.input
}

async fn refuse(
    id: &str,
    name: &str,
    output: &mut TurnOutput<'_>,
) -> Result<Outcome, TurnStreamError> {
    emit(
        output,
        TurnEvent::ToolCall(call_event(id, name, Map::new())),
    )
    .await?;
    emit(
        output,
        TurnEvent::ToolResult(result_event(
            id,
            None,
            Some("The tool may have run before Gobby refused it."),
        )),
    )
    .await?;
    Ok(Outcome::Refused)
}

fn call_event(id: &str, name: &str, arguments: Map<String, Value>) -> ToolCallEvent {
    let server_name = arguments
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into();
    ToolCallEvent {
        tool_call_id: id.into(),
        tool_name: name.into(),
        server_name,
        arguments,
        status: None,
        tool_kind: None,
        locations: None,
        content_blocks: None,
        raw_output: None,
    }
}

fn result_event(id: &str, result: Option<Value>, error: Option<&str>) -> ToolResultEvent {
    ToolResultEvent {
        tool_call_id: id.into(),
        success: error.is_none(),
        result,
        error: error.map(str::to_owned),
        locations: None,
        content_blocks: None,
        raw_output: None,
    }
}

async fn emit(output: &mut TurnOutput<'_>, event: TurnEvent) -> Result<(), TurnStreamError> {
    output
        .event(event)
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}
