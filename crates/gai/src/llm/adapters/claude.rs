//! Ordinary Claude text request and result wire. Session setup is a separate transport concern.

use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::child::{LinePredicate, StagedInput};
use serde_json::{Map, Value, json};

use super::{Invocation, Output, model_arg};
use crate::llm::generation::TextResult;
use crate::llm::{GenerationError, TextGenerationRequest};

// Python: claude_sdk.py:66-171, pinned SDK public user-message wire.
pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Invocation, GenerationError> {
    let system = request
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or("You are a helpful assistant.");
    let mut args = ["--output-format", "stream-json", "--system-prompt", system]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    model_arg(&mut args, model);
    append_effort(&mut args, effort);
    args.extend([
        OsString::from("--input-format"),
        OsString::from("stream-json"),
    ]);
    let (initialize, stage) = initialize(user_line(&request.prompt)?)?;
    Ok(Invocation {
        args,
        stdin: Some(initialize),
        stage: Some(stage),
        output: Output::ClaudeResult,
    })
}

/// The SDK's initialize exchange (pinned SDK _internal/query.py:124, 231-279, 320-328): the
/// control request goes first, and the user line follows only after the CLI's successful
/// control response with the same request ID, within the SDK's 60 s bound.
fn initialize(user: Vec<u8>) -> Result<(Vec<u8>, StagedInput), GenerationError> {
    // The SDK's IDs are `req_<counter>_<4 random bytes as hex>`; this is the first request.
    let random = RandomState::new().build_hasher().finish() & 0xffff_ffff;
    let id = format!("req_1_{random:08x}");
    let mut request = serde_json::to_vec(&json!({
        "type": "control_request",
        "request_id": id,
        "request": {"subtype": "initialize", "hooks": null},
    }))
    .map_err(|_| GenerationError::Failed("Could not encode Claude initialize request".into()))?;
    request.push(b'\n');
    let matches: LinePredicate = Arc::new(move |line: &[u8]| {
        serde_json::from_slice::<Value>(line).is_ok_and(|event| {
            event.get("type").and_then(Value::as_str) == Some("control_response")
                && event.pointer("/response/subtype").and_then(Value::as_str) == Some("success")
                && event
                    .pointer("/response/request_id")
                    .and_then(Value::as_str)
                    == Some(id.as_str())
        })
    });
    Ok((
        request,
        StagedInput {
            rest: user,
            bound: Duration::from_secs(60),
            // The SDK's default stdout buffer limit (subprocess_cli.py:35, 1 MiB).
            line_limit: 1024 * 1024,
            matches,
        },
    ))
}

/// The ordinary user line; the transport must complete session setup before writing it.
fn user_line(prompt: &str) -> Result<Vec<u8>, GenerationError> {
    let mut line = serde_json::to_vec(&json!({
        "type": "user",
        "session_id": "",
        "message": {"role": "user", "content": prompt},
        "parent_tool_use_id": null,
    }))
    .map_err(|_| GenerationError::Failed("Could not encode Claude user message".into()))?;
    line.push(b'\n');
    Ok(line)
}

pub(super) fn finish(stdout: &[u8]) -> Result<TextResult, GenerationError> {
    let stream = std::str::from_utf8(stdout)
        .map_err(|_| GenerationError::Failed("Invalid Claude output encoding".into()))?;
    let mut text = String::new();
    let mut usage = None;
    for line in stream.lines().filter(|line| !line.trim().is_empty()) {
        let event: Value = serde_json::from_str(line)
            .map_err(|_| GenerationError::Failed("Invalid Claude output event".into()))?;
        match event.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(content) = event.pointer("/message/content").and_then(Value::as_array) {
                    for block in content {
                        if block.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(part) = block.get("text").and_then(Value::as_str)
                        {
                            text.push_str(part);
                        }
                    }
                }
            }
            Some("result") => {
                if event.get("is_error").and_then(Value::as_bool) == Some(true) {
                    return Err(GenerationError::Failed("Claude generation failed".into()));
                }
                if let Some(result) = event
                    .get("result")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    text = result.to_owned();
                }
                if let Some(normalized) = event.get("usage").and_then(normalize_usage) {
                    usage = Some(normalized);
                }
            }
            _ => {}
        }
    }
    if text.trim().is_empty() {
        return Err(GenerationError::Failed(
            "Claude returned blank content".into(),
        ));
    }
    Ok(TextResult { text, usage })
}

// Python: claude_payloads.py:16-77. Boolean and noninteger values are omitted.
fn normalize_usage(value: &Value) -> Option<Map<String, Value>> {
    let fields = [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
    ];
    let mut usage: Map<String, Value> = fields
        .into_iter()
        .filter_map(|key| {
            value
                .get(key)
                .filter(|v| v.is_i64() || v.is_u64())
                .map(|v| (key.to_owned(), v.clone()))
        })
        .collect();
    for (alias, source) in [
        ("prompt_tokens", "input_tokens"),
        ("completion_tokens", "output_tokens"),
    ] {
        if !usage.contains_key(alias)
            && let Some(count) = usage.get(source).cloned()
        {
            usage.insert(alias.into(), count);
        }
    }
    if !usage.contains_key("total_tokens") {
        let parts = [
            "prompt_tokens",
            "completion_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ];
        if parts.iter().any(|key| usage.contains_key(*key)) {
            let sum: i128 = parts
                .iter()
                .filter_map(|key| usage.get(*key))
                .map(|count| {
                    count
                        .as_i64()
                        .map(i128::from)
                        .or_else(|| count.as_u64().map(i128::from))
                        .unwrap_or(0)
                })
                .sum();
            if let Some(total) = u64::try_from(sum)
                .ok()
                .map(Value::from)
                .or_else(|| i64::try_from(sum).ok().map(Value::from))
            {
                usage.insert("total_tokens".into(), total);
            }
        }
    }
    (!usage.is_empty()).then_some(usage)
}

pub(in crate::llm) mod retry;

fn append_effort(args: &mut Vec<OsString>, effort: Option<&str>) {
    if let Some(effort) = effort {
        args.extend(["--effort".into(), effort.into()]);
    }
}

#[cfg(test)]
#[path = "claude/tests.rs"]
mod tests;
