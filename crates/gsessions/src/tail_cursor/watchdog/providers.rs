use super::{ProviderErrorKind, Source, TailKind, WatchdogActivity, WatchdogTurn};
use crate::tail_cursor::stored_time;
use chrono::{DateTime, Datelike, Utc};
use serde_json::Value;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

const CODEX_CAPACITY_MESSAGE: &str = "Selected model is at capacity. Please try a different model.";
const CLAUDE_ERROR_TEXT_LIMIT: usize = 160;

#[derive(Default)]
pub(super) struct Record {
    pub timestamp: Option<DateTime<Utc>>,
    pub turn: Option<WatchdogTurn>,
    pub model_output: bool,
    pub error: Option<(ProviderErrorKind, String)>,
    pub error_detail: String,
    pub activity: Option<WatchdogActivity>,
    pub tail: Option<TailKind>,
}

// None denotes an ignored record. Err denotes malformed structural fields.
type Classification = Result<Option<Record>, ()>;

pub(super) fn starts_turn(source: Source, data: &Value) -> bool {
    match source {
        Source::Claude => data["type"] == "user" && claude_user_start(data) == Ok(true),
        Source::Codex => data["type"] == "event_msg" && data["payload"]["type"] == "task_started",
        Source::Grok => grok_update(data).is_ok_and(|update| {
            update.is_some_and(|update| {
                update["sessionUpdate"] == "user_message_chunk" && update["content"].is_object()
            })
        }),
        Source::Droid | Source::Agy => false,
    }
}

pub(super) fn classify(source: Source, data: &Value) -> Classification {
    match source {
        Source::Claude => claude(data),
        Source::Codex => codex(data),
        Source::Droid => droid(data),
        Source::Grok => grok(data),
        Source::Agy => agy(data),
    }
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    stored_time(value).filter(|value| (1..=9999).contains(&value.year()))
}

fn blocks(message: &Value) -> Result<&[Value], ()> {
    let values = message["content"].as_array().ok_or(())?;
    values
        .iter()
        .all(|block| block["type"].is_string())
        .then_some(values.as_slice())
        .ok_or(())
}

fn has_block(blocks: &[Value], kind: &str) -> bool {
    blocks.iter().any(|block| block["type"] == kind)
}

fn block_activity(blocks: &[Value], report_tool_result: bool) -> WatchdogActivity {
    if has_block(blocks, "thinking") {
        WatchdogActivity::Reasoning
    } else if has_block(blocks, "tool_use")
        || (report_tool_result && has_block(blocks, "tool_result"))
    {
        WatchdogActivity::Tool
    } else if has_block(blocks, "text") {
        WatchdogActivity::Message
    } else {
        WatchdogActivity::Other
    }
}

fn claude_user_start(data: &Value) -> Result<bool, ()> {
    let message = &data["message"];
    if message["role"] != "user" {
        return Err(());
    }
    if message["content"].is_string() {
        return Ok(true);
    }
    Ok(!has_block(blocks(message)?, "tool_result"))
}

fn claude(data: &Value) -> Classification {
    let mut record = Record {
        timestamp: timestamp(&data["timestamp"]),
        tail: Some(TailKind::Other),
        ..Record::default()
    };
    match data["type"].as_str().ok_or(())? {
        "user" => {
            if claude_user_start(data)? {
                record.turn = Some(WatchdogTurn::Started);
                record.activity = Some(WatchdogActivity::UserInput);
            } else {
                record.tail = Some(TailKind::ToolUpdate);
            }
        }
        "assistant" => {
            let message = &data["message"];
            if message["role"] != "assistant" {
                return Err(());
            }
            let content = blocks(message)?;
            record.model_output = true;
            record.activity = Some(block_activity(content, false));
            if data
                .get("isApiErrorMessage")
                .map_or(Ok(false), |value| value.as_bool().ok_or(()))?
            {
                let error = claude_error(data);
                if error.0 == ProviderErrorKind::Terminal {
                    record.error_detail = claude_diagnostic(content);
                }
                record.error = Some(error);
            }
        }
        "system" => {
            if data["subtype"].as_str().ok_or(())? == "turn_duration" {
                data["durationMs"].as_u64().ok_or(())?;
                data["messageCount"].as_u64().ok_or(())?;
                record.turn = Some(WatchdogTurn::Completed);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(record))
}

fn claude_error(data: &Value) -> (ProviderErrorKind, String) {
    let status = data["apiErrorStatus"].as_i64();
    let label = match (data["error"].as_str(), status) {
        (Some("authentication_failed"), _) => "authentication_failed",
        (Some("oauth_org_not_allowed"), _) => "oauth_org_not_allowed",
        (_, Some(401 | 403)) => "authentication_failed",
        (_, Some(500..=599)) => "server_error",
        _ => return (ProviderErrorKind::ApiError, "api_error".into()),
    };
    let reason = match status {
        Some(status) => format!("{label} (HTTP {status})"),
        None => label.to_owned(),
    };
    (ProviderErrorKind::Terminal, reason)
}

fn claude_diagnostic(content: &[Value]) -> String {
    let text = content
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .flat_map(|text| text.chars().chain(std::iter::once(' ')));
    let mut detail = String::new();
    let mut remaining = CLAUDE_ERROR_TEXT_LIMIT;
    let mut separated = false;
    for character in text {
        if character.is_whitespace()
            || matches!(
                character.general_category_group(),
                GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
            )
        {
            separated = !detail.is_empty();
            continue;
        }
        if separated {
            if remaining == 1 {
                break;
            }
            detail.push(' ');
            remaining -= 1;
            separated = false;
        }
        detail.push(character);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    detail
}

fn codex(data: &Value) -> Classification {
    let kind = data["type"].as_str().ok_or(())?;
    if !matches!(kind, "response_item" | "event_msg") {
        return Ok(None);
    }
    let payload = &data["payload"];
    let event = payload["type"].as_str().ok_or(())?;
    let mut record = Record {
        timestamp: timestamp(&data["timestamp"]),
        ..Record::default()
    };
    if kind == "response_item" {
        record.model_output = event != "message" || payload["role"] != "user";
        record.tail = Some(TailKind::from_payload(event));
        record.activity = Some(match event {
            "reasoning" => WatchdogActivity::Reasoning,
            "message" if payload["role"] == "user" => WatchdogActivity::UserInput,
            "message" => WatchdogActivity::Message,
            "custom_tool_call"
            | "custom_tool_call_output"
            | "function_call"
            | "function_call_output"
            | "web_search_call" => WatchdogActivity::Tool,
            _ => WatchdogActivity::Other,
        });
        return Ok(Some(record));
    }
    match event {
        "context_compacted" => return Ok(None),
        "task_started" => record.turn = Some(WatchdogTurn::Started),
        "turn_aborted" => record.turn = Some(WatchdogTurn::Aborted),
        "task_complete" => {
            record.turn = Some(WatchdogTurn::Completed);
            let error = &payload["error"];
            let code = error["codex_error_info"].as_str();
            let message = error["message"].as_str();
            if code != Some("server_overloaded")
                && [code, message]
                    .into_iter()
                    .flatten()
                    .any(|value| !value.trim().is_empty())
            {
                let reason = if code == Some("usage_limit_exceeded") {
                    "usage_limit_exceeded"
                } else {
                    "provider_error"
                };
                record.error = Some((ProviderErrorKind::Terminal, reason.into()));
            }
        }
        "error"
            if payload["message"] == CODEX_CAPACITY_MESSAGE
                && payload["codex_error_info"] == "server_overloaded" =>
        {
            record.error = Some((ProviderErrorKind::Capacity, "server_overloaded".into()));
        }
        "agent_message" | "agent_reasoning" => record.model_output = true,
        _ => {}
    }
    Ok(Some(record))
}

fn droid(data: &Value) -> Classification {
    let mut record = Record {
        timestamp: timestamp(&data["timestamp"]),
        tail: Some(TailKind::Other),
        ..Record::default()
    };
    match data["type"].as_str().ok_or(())? {
        "session_start" => {}
        "session_end" => record.turn = Some(WatchdogTurn::Completed),
        "todo_state" => {
            let todos = &data["todos"];
            if !todos.is_array() && !todos["todos"].is_string() {
                return Err(());
            }
        }
        "message" => {
            let message = &data["message"];
            let content = blocks(message)?;
            match message["role"].as_str() {
                Some("assistant") => {
                    record.model_output = true;
                    record.activity = Some(block_activity(content, true));
                }
                Some("user") => record.activity = Some(WatchdogActivity::UserInput),
                _ => return Err(()),
            }
            if has_block(content, "tool_result")
                && !has_block(content, "thinking")
                && !has_block(content, "tool_use")
            {
                record.tail = Some(TailKind::ToolUpdate);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(record))
}

fn grok_update(data: &Value) -> Result<Option<&Value>, ()> {
    if !matches!(
        data["method"].as_str(),
        Some("session/update" | "_x.ai/session/update" | "_x.ai/session_notification")
    ) {
        return Ok(None);
    }
    let update = &data["params"]["update"];
    update.is_object().then_some(Some(update)).ok_or(())
}

fn grok(data: &Value) -> Classification {
    let Some(update) = grok_update(data)? else {
        return Ok(None);
    };
    let params = &data["params"];
    let kind = update["sessionUpdate"].as_str().ok_or(())?;
    let mut record = Record {
        timestamp: epoch(&data["timestamp"], 1.0)
            .or_else(|| epoch(&params["_meta"]["agentTimestampMs"], 1000.0)),
        tail: Some(TailKind::from_payload(kind)),
        ..Record::default()
    };
    match kind {
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            if !update["content"].is_object() {
                return Err(());
            }
            if kind == "user_message_chunk" {
                record.turn = Some(WatchdogTurn::Started);
                record.activity = Some(WatchdogActivity::UserInput);
            } else {
                record.model_output = true;
                record.activity = Some(if kind == "agent_thought_chunk" {
                    WatchdogActivity::Reasoning
                } else {
                    WatchdogActivity::Message
                });
            }
        }
        "turn_completed" => {
            update["prompt_id"].as_str().ok_or(())?;
            record.turn = Some(match update["stop_reason"].as_str().ok_or(())? {
                "end_turn" => WatchdogTurn::Completed,
                _ => WatchdogTurn::Aborted,
            });
        }
        "retry_state" => {
            let attempt = update["attempt"].as_u64().ok_or(())?;
            let maximum = update["max_retries"].as_u64().ok_or(())?;
            if update["type"] != "retrying"
                || maximum == 0
                || attempt > maximum
                || !update["reason"].is_string()
            {
                return Err(());
            }
            record.error = Some((ProviderErrorKind::Retry, "retrying".into()));
        }
        kind if kind.starts_with("tool_call") => {
            record.model_output = true;
            record.activity = Some(WatchdogActivity::Tool);
        }
        _ => return Ok(None),
    }
    Ok(Some(record))
}

fn epoch(value: &Value, divisor: f64) -> Option<DateTime<Utc>> {
    let micros = value.as_f64()? / divisor * 1_000_000.0;
    DateTime::from_timestamp_micros(micros.round_ties_even() as i64)
        .filter(|value| (1..=9999).contains(&value.year()))
}

fn agy(data: &Value) -> Classification {
    let source = data["source"].as_str().ok_or(())?;
    let kind = data["type"].as_str().ok_or(())?;
    let mut record = Record {
        timestamp: timestamp(&data["created_at"]),
        tail: Some(TailKind::Other),
        ..Record::default()
    };
    match (source, kind) {
        ("USER_EXPLICIT", "USER_INPUT") => {
            record.turn = Some(WatchdogTurn::Started);
            record.activity = Some(WatchdogActivity::UserInput);
        }
        ("MODEL", "PLANNER_RESPONSE") => {
            record.model_output = true;
            let has_tools = data["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty());
            record.activity = Some(if has_tools {
                record.tail = Some(TailKind::ToolCall);
                WatchdogActivity::Tool
            } else if data["thinking"]
                .as_str()
                .is_some_and(|thinking| !thinking.is_empty())
            {
                WatchdogActivity::Reasoning
            } else {
                WatchdogActivity::Message
            });
            if !has_tools
                && data["content"]
                    .as_str()
                    .is_some_and(|content| !content.is_empty())
            {
                record.turn = Some(WatchdogTurn::Completed);
            }
        }
        ("MODEL", _) => {
            record.activity = Some(WatchdogActivity::Tool);
            record.tail = Some(TailKind::ToolUpdate);
        }
        _ => return Ok(None),
    }
    Ok(Some(record))
}
