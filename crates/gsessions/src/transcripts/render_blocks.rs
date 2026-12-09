use gobby_core::admission::{is_py_space, py_strip};
use serde_json::{Value, json};

use super::parser::truthy;
use super::protocol::ParsedMessage;
use super::protocol_text::{
    Segment, looks_like_bootstrap, protocol_segment, sanitize_visible, segments,
};
use super::render::{RenderedBlock, RenderedMessage};
use super::tool_activity::{classify_tool, extract_result_metadata};

pub(super) type ContentKey = (
    Option<String>,
    String,
    Value,
    Option<String>,
    Option<String>,
);

pub(super) fn skip_render(kind: &str) -> bool {
    matches!(
        kind,
        "hook_prompt" | "session_title" | "usage" | "turn_completed" | "unmodeled_record"
    )
}

pub(super) fn classify_role(message: &ParsedMessage) -> &str {
    if let Some(text) = message.content.as_str()
        && ([
            "Stop hook feedback:",
            "PreToolUse hook",
            "PostToolUse hook",
            "UserPromptSubmit hook",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
            || (message.role == "user"
                && message.content_type == "text"
                && (looks_like_bootstrap(text) || protocol_only(&segments(text, 0)))))
    {
        return "system";
    }
    &message.role
}

pub(super) fn role_after_text<'a>(message: &ParsedMessage, role: &'a str) -> &'a str {
    if message.content_type == "text"
        && let Some(text) = message.content.as_str()
        && (looks_like_bootstrap(text) || protocol_only(&segments(text, 0)))
    {
        return "system";
    }
    role
}

fn protocol_only(segments: &[Segment]) -> bool {
    let mut protocol = false;
    for segment in segments {
        match segment {
            Segment::Text(text) if !py_strip(text).is_empty() => return false,
            Segment::Protocol(_) => protocol = true,
            _ => {}
        }
    }
    protocol
}

pub(super) fn content_key(message: &ParsedMessage) -> Option<ContentKey> {
    (!message.content.is_object() && !message.content.is_array()).then(|| {
        (
            message.message_id.clone(),
            message.content_type.clone(),
            message.content.clone(),
            message.tool_use_id.clone(),
            message.tool_name.clone(),
        )
    })
}

pub(super) fn block(
    kind: &str,
    line: usize,
    content: Value,
    tool_calls: Option<Vec<Value>>,
) -> RenderedBlock {
    RenderedBlock {
        kind: kind.into(),
        content,
        tool_calls,
        source_line: Some(line),
        ..RenderedBlock::default()
    }
}

fn render_text(active: &mut RenderedMessage, text: &str, index: usize) {
    if let Some(last) = active
        .content_blocks
        .last_mut()
        .filter(|last| last.kind == "text")
        && let Value::String(previous) = &mut last.content
    {
        previous.push_str(text);
    } else {
        if active
            .content_blocks
            .last()
            .is_some_and(|last| last.kind == "tool_chain")
            && active
                .content
                .chars()
                .next_back()
                .is_some_and(|c| !is_py_space(c))
            && text.chars().next().is_some_and(|c| !is_py_space(c))
        {
            active.content.push(' ');
        }
        active
            .content_blocks
            .push(block("text", index, text.into(), None));
    }
    active.content.push_str(text);
}

fn render_protocol(active: &mut RenderedMessage, mut call: Value, index: usize) {
    call["error"] = Value::Null;
    call["result"]["truncated"] = Value::Bool(false);
    if let Some(calls) = active
        .content_blocks
        .last_mut()
        .filter(|last| last.kind == "tool_chain")
        .and_then(|last| last.tool_calls.as_mut())
        .filter(|calls| {
            !calls.is_empty() && calls.iter().all(|call| call["tool_type"] == "protocol")
        })
    {
        calls.push(call);
    } else {
        active
            .content_blocks
            .push(block("tool_chain", index, Value::Null, Some(vec![call])));
    }
}

fn render_text_segments(active: &mut RenderedMessage, text: &str, index: usize) {
    if looks_like_bootstrap(text) {
        active.role = "system".into();
        if let Segment::Protocol(call) =
            protocol_segment("system_instructions", py_strip(text), "", index, 0)
        {
            render_protocol(active, call, index);
        }
        return;
    }
    let parts = segments(text, index);
    if protocol_only(&parts) {
        active.role = "system".into();
    }
    for part in parts {
        match part {
            Segment::Text(text) => render_text(active, &text, index),
            Segment::Protocol(call) => render_protocol(active, call, index),
        }
    }
}

pub(super) fn process_block<'a>(
    active: &mut RenderedMessage,
    message: &'a ParsedMessage,
) -> Option<&'a str> {
    if message.content_type == "text"
        && let Some(text) = message.content.as_str()
    {
        render_text_segments(active, text, message.index);
        return None;
    }
    let content = match &message.content {
        Value::String(text) => Value::String(sanitize_visible(text).into_owned()),
        content => content.clone(),
    };
    let original = message.content_type.as_str();
    let rendered = match original {
        "tool_use" | "mcp_tool_use" => {
            active.content_blocks.push(block(
                "tool_chain",
                message.index,
                Value::Null,
                Some(vec![tool_call(message, false)]),
            ));
            return message.tool_use_id.as_deref().filter(|id| !id.is_empty());
        }
        "web_search_tool_result" => block(
            "web_search_result",
            message.index,
            message.tool_result.clone().map_or(content, Value::Object),
            None,
        ),
        "text" | "thinking" | "compaction_summary" => block(original, message.index, content, None),
        "image" | "document" => {
            let mut rendered = block(original, message.index, Value::Null, None);
            rendered.source = Some(if content.is_object() {
                content
            } else {
                json!({"data": content.as_str().map_or_else(|| content.to_string(), str::to_owned)})
            });
            rendered
        }
        "tool_reference" => {
            let mut rendered = block(original, message.index, Value::Null, None);
            if let Some(name) = message
                .tool_name
                .as_deref()
                .filter(|name| !name.is_empty())
                .or_else(|| content.as_str())
                .filter(|name| !name.is_empty())
            {
                rendered.tool_name = Some(name.into());
                rendered.server_name = classify_tool(Some(name), None)
                    .1
                    .or_else(|| Some("builtin".into()));
            }
            rendered
        }
        _ => {
            let mut rendered = block("unknown", message.index, content, None);
            rendered.block_type = Some(original.into());
            rendered.raw = Some(Value::Object(message.raw_json.clone()));
            rendered
        }
    };
    if rendered.kind == "thinking"
        && (!truthy(&rendered.content)
            || rendered
                .content
                .as_str()
                .is_some_and(|text| py_strip(text).is_empty()))
    {
        return None;
    }
    if matches!(rendered.kind.as_str(), "thinking" | "text")
        && let Some(previous) = active
            .content_blocks
            .last_mut()
            .filter(|previous| previous.kind == rendered.kind)
    {
        if let (Value::String(previous), Some(text)) =
            (&mut previous.content, rendered.content.as_str())
        {
            previous.push_str(text);
        }
    } else {
        if original == "text"
            && let Some(text) = rendered.content.as_str()
        {
            active.content.push_str(text);
        }
        active.content_blocks.push(rendered);
    }
    None
}

fn tool_call(message: &ParsedMessage, orphan: bool) -> Value {
    let fallback = if orphan { "unknown_result" } else { "unknown" };
    let name = message.tool_name.as_deref().filter(|name| !name.is_empty());
    let arguments = Value::Object(message.tool_input.clone().unwrap_or_default());
    let (kind, server) = if orphan {
        classify_tool(name.or(Some(fallback)), None)
    } else {
        classify_tool(name, Some(&arguments))
    };
    let id = message
        .tool_use_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let prefix = if orphan { "orphan-result" } else { "call" };
            format!("{prefix}-{}", message.index)
        });
    let result = if orphan {
        tool_result(message, kind, &arguments)
    } else {
        Value::Null
    };
    json!({"id": id, "tool_name": name.unwrap_or(fallback), "server_name": server.as_deref().unwrap_or("unknown"),
        "tool_type": kind, "arguments": arguments, "result": result, "status": if orphan { "completed" } else { "pending" }, "error": null})
}

pub(super) fn orphan_result(message: &ParsedMessage) -> Value {
    tool_call(message, true)
}

pub(super) fn pair_result(block: &mut RenderedBlock, message: &ParsedMessage) {
    if let Some(call) = block
        .tool_calls
        .as_mut()
        .and_then(|calls| calls.first_mut())
    {
        let kind = call["tool_type"].as_str().unwrap_or("unknown");
        call["result"] = tool_result(message, kind, &call["arguments"]);
        call["status"] = "completed".into();
    }
}

fn tool_result(message: &ParsedMessage, kind: &str, arguments: &Value) -> Value {
    let (content, result_kind) = match &message.tool_result {
        Some(result) => (Value::Object(result.clone()), "json"),
        None => (message.content.clone(), "text"),
    };
    let metadata = extract_result_metadata(kind, &content, Some(arguments));
    json!({"content": content, "kind": result_kind, "truncated": false, "metadata": metadata})
}
