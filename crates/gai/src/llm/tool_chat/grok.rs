//! Dormant Grok tool-chat result and session provenance.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;

use gobby_core::ai::generation::{StopReason, ToolError, ToolPolicy};
use serde_json::Value;

use super::super::tools::{validate_read_only_command, validate_read_only_policy};

/// Evidence supplied by the exchange for one session.
pub struct GrokToolChatSessionLog {
    pub session_id: String,
    pub signals: Option<String>,
    pub updates: Vec<String>,
}

/// Data supplied by a caller-provided synthetic exchange.
pub struct GrokToolChatOutput {
    pub result: String,
    pub session_log: Option<GrokToolChatSessionLog>,
}

/// Final text and provider-reported investigation metadata.
#[derive(Debug, PartialEq, Eq)]
pub struct GrokToolChatOutcome {
    pub text: String,
    pub stop_reason: Option<StopReason>,
    pub tool_use_count: usize,
    pub tools: BTreeMap<String, usize>,
    pub turns: Option<usize>,
}

/// Resolves a supplied result and its matching session log under a read-only policy.
/// The exchange supplies bounded data, enforces the approved policy for any
/// execution it owns, and observes the caller's overall deadline.
pub async fn run_grok_tool_chat<F, Fut>(
    policy: ToolPolicy,
    exchange: F,
) -> io::Result<GrokToolChatOutcome>
where
    F: FnOnce(ToolPolicy) -> Fut,
    Fut: Future<Output = io::Result<GrokToolChatOutput>>,
{
    validate_read_only_policy(&policy).map_err(invalid_policy)?;
    for command in &policy.tools {
        validate_read_only_command(command).map_err(invalid_policy)?;
    }
    let output = exchange(policy).await?;
    let result: Value = serde_json::from_str(&output.result)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let stop_reason = match result["stopReason"].as_str() {
        Some("EndTurn" | "end_turn") => Some(StopReason::Completed),
        Some("MaxTurnRequests" | "max_turn_requests") => Some(StopReason::MaxTurns),
        _ => None,
    };
    let text = result["text"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| (stop_reason == Some(StopReason::MaxTurns)).then_some(""))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Grok omitted a final message")
        })?;
    let mut outcome = GrokToolChatOutcome {
        text: text.to_owned(),
        stop_reason,
        tool_use_count: 0,
        tools: BTreeMap::new(),
        turns: optional_count(&result["num_turns"]),
    };
    if let Some(log) = output.session_log.filter(|log| {
        !log.session_id.is_empty() && result["sessionId"].as_str() == Some(log.session_id.as_str())
    }) {
        record_provenance(&mut outcome, log);
    }
    Ok(outcome)
}

fn invalid_policy(error: ToolError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
}

fn optional_count(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

fn record_provenance(outcome: &mut GrokToolChatOutcome, log: GrokToolChatSessionLog) {
    let signals = log
        .signals
        .and_then(|signals| serde_json::from_str::<Value>(&signals).ok())
        .unwrap_or_default();
    outcome.turns = optional_count(&signals["turnCount"]);
    for line in log.updates {
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let update = &event["params"]["update"];
        if event["method"] != "session/update" || update["sessionUpdate"] != "tool_call" {
            continue;
        }
        let title = update["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .unwrap_or("tool");
        outcome.tool_use_count += 1;
        *outcome.tools.entry(title.to_owned()).or_default() += 1;
    }
    if outcome.tool_use_count == 0 {
        outcome.tool_use_count = optional_count(&signals["toolCallCount"]).unwrap_or_default();
        if outcome.tool_use_count > 0
            && let Some(tools) = signals["toolsUsed"].as_array()
        {
            for tool in tools.iter().filter_map(Value::as_str) {
                *outcome.tools.entry(tool.to_owned()).or_default() += 1;
            }
        }
    }
}
