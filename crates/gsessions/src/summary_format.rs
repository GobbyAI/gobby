//! Text formatting and prompt rendering for session summaries.

use std::collections::BTreeMap;

use gobby_core::admission::py_strip;
use gobby_core::json::indent::dumps2;
use serde_json::{Map, Value};

use crate::analyzer::HandoffContext;
use crate::open_tool_errors::{normalize_open_tool_error_records, python_str};
use crate::transcripts::parser::truthy;

pub(crate) const TRUNCATED: &str = "\n... [truncated]";
/// Words near the start of a tool result that earn it a longer preview.
const TELLING_RESULTS: [&str; 14] = [
    "Error",
    "error",
    "ERROR",
    "Failed",
    "failed",
    "Traceback",
    "Exception",
    "FAIL",
    "AssertionError",
    "pytest",
    "PASSED",
    "FAILED",
    "test_",
    "npm test",
];
/// Placeholders that render empty when the context leaves them out.
const SUMMARY_KEYS: [&str; 13] = [
    "transcript_summary",
    "git_status",
    "file_changes",
    "git_diff_summary",
    "structured_context",
    "claimed_tasks",
    "session_memories",
    "first_digest_turn",
    "recent_digest_turns",
    "session_tasks",
    "todo_list",
    "previous_summary",
    "mode",
];
/// Names that Jinja gives a meaning of its own.
const JINJA_NAMES: [&str; 14] = [
    "not",
    "true",
    "false",
    "none",
    "True",
    "False",
    "None",
    "self",
    "range",
    "dict",
    "lipsum",
    "cycler",
    "joiner",
    "namespace",
];

#[derive(Debug, PartialEq, Eq)]
pub enum SummaryPromptError {
    Empty,
    MissingPlaceholder(String),
    Format(String),
    UnsupportedTemplate { path: String },
}

fn preview(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}{TRUNCATED}", &text[..end]),
        None => text.to_owned(),
    }
}

fn result_preview(text: &str) -> String {
    let head: String = text.chars().take(500).collect();
    let telling = TELLING_RESULTS.iter().any(|word| head.contains(word));
    preview(text, if telling { 1_000 } else { 200 })
}

fn field(fields: &Map<String, Value>, key: &str, default: &str) -> String {
    fields
        .get(key)
        .map_or_else(|| default.to_owned(), python_str)
}

/// Python's `fields.get(first) or fields.get(second)`.
fn either<'a>(fields: &'a Map<String, Value>, first: &str, second: &str) -> Option<&'a Value> {
    fields
        .get(first)
        .filter(|value| truthy(value))
        .or_else(|| fields.get(second))
}

/// Print each turn as `[Turn N - role]: text`. A turn without text is skipped but counted.
pub fn format_turns_for_llm(turns: &[Value]) -> String {
    let formatted: Vec<_> = turns
        .iter()
        .enumerate()
        .filter_map(|(index, turn)| {
            let (role, text) = format_turn(turn.as_object()?)?;
            (!py_strip(&text).is_empty()).then(|| format!("[Turn {} - {role}]: {text}", index + 1))
        })
        .collect();
    formatted.join("\n\n")
}

/// A turn whose `message` names a role, or an untyped turn, is a chat message. Any other turn is
/// read by its `type`.
fn format_turn(turn: &Map<String, Value>) -> Option<(String, String)> {
    let message = turn.get("message").and_then(Value::as_object);
    if let Some(message) = message.filter(|message| message.contains_key("role")) {
        return Some(format_chat(message));
    }
    match turn.get("type").filter(|kind| truthy(kind)) {
        Some(kind) => format_typed(turn, kind.as_str().unwrap_or_default()),
        None => Some(format_chat(message.unwrap_or(turn))),
    }
}

fn format_typed(turn: &Map<String, Value>, kind: &str) -> Option<(String, String)> {
    match kind {
        "init" | "result" => None,
        "message" => {
            let role = match field(turn, "role", "unknown") {
                role if role == "model" => "assistant".into(),
                role => role,
            };
            let text = match turn.get("content") {
                Some(Value::Array(parts)) => {
                    let parts: Vec<_> = parts.iter().map(python_str).collect();
                    parts.join(" ")
                }
                _ => field(turn, "content", ""),
            };
            Some((role, text))
        }
        "tool_use" => {
            let name = either(turn, "tool_name", "function_name")
                .map_or_else(|| "unknown".into(), python_str);
            let input = either(turn, "parameters", "args")
                .filter(|input| truthy(input))
                .map(|input| preview(&python_str(input), 100))
                .unwrap_or_default();
            Some(("assistant".into(), format!("[Tool: {name}] {input}")))
        }
        "tool_result" => {
            let output = either(turn, "output", "result").map(python_str)?;
            if py_strip(&output).is_empty() {
                return None;
            }
            let source = turn
                .get("tool_name")
                .filter(|name| truthy(name))
                .map(|name| format!(" from {}", python_str(name)))
                .unwrap_or_default();
            let text = format!("[Result{source}]: {}", result_preview(&output));
            Some(("tool".into(), text))
        }
        _ => {
            let content = turn.get("content").or_else(|| turn.get("message"));
            let text = content.map(python_str).unwrap_or_default();
            Some(("unknown".into(), preview(&text, 200)))
        }
    }
}

fn format_chat(message: &Map<String, Value>) -> (String, String) {
    let text = match message.get("content") {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(Value::as_object)
            .filter_map(format_block)
            .collect::<Vec<_>>()
            .join(" "),
        _ => field(message, "content", ""),
    };
    (field(message, "role", "unknown"), text)
}

fn format_block(block: &Map<String, Value>) -> Option<String> {
    match block.get("type")?.as_str()? {
        "text" => Some(field(block, "text", "")),
        "thinking" => Some(format!("[Thinking: {}]", field(block, "thinking", ""))),
        "tool_use" => Some(format!("[Tool: {}]", field(block, "name", "unknown"))),
        "tool_result" => {
            let output = match block.get("content") {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| match item.as_object() {
                        Some(item) => either(item, "text", "content")
                            .map(python_str)
                            .unwrap_or_default(),
                        None => python_str(item),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => field(block, "content", ""),
            };
            (!py_strip(&output).is_empty())
                .then(|| format!("[Result: {}]", result_preview(&output)))
        }
        _ => None,
    }
}

/// List stored tool errors with how to fetch each one in full. Malformed records are left out.
pub fn format_unresolved_errors(records: &[Value]) -> String {
    let lines: Vec<_> = records
        .iter()
        .flat_map(|record| normalize_open_tool_error_records(&Value::Array(vec![record.clone()])))
        .map(|error| {
            let shown: String = error.error.chars().take(300).collect();
            format!(
                "- error_id: {id} | tool: {} | target: {} | error preview: {shown} | \
                 full error: get_variable(name=\"open_tool_errors\", session_id=<current>), \
                 then select the record by error_id=\"{id}\" | count: {}",
                error.tool,
                error.target_key,
                error.count,
                id = error.error_id,
            )
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("Unresolved Tool Errors:\n{}", lines.join("\n"))
}

fn bullets<T>(title: &str, items: &[T], line: impl Fn(&T) -> String) -> Option<String> {
    let lines: Vec<_> = items
        .iter()
        .map(|item| format!("  - {}", line(item)))
        .collect();
    (!lines.is_empty()).then(|| format!("{title}:\n{}", lines.join("\n")))
}

fn newest<T>(items: &[T], limit: usize) -> &[T] {
    &items[items.len().saturating_sub(limit)..]
}

pub fn format_structured_context(context: &HandoffContext) -> String {
    let task = context.active_gobby_task.as_ref();
    let sections = [
        task.filter(|task| truthy(task))
            .map(|task| match task.as_object() {
                Some(task) => format!(
                    "Active Task: {} (#{}, status: {})",
                    field(task, "title", "Untitled"),
                    field(task, "id", "?"),
                    field(task, "status", "unknown"),
                ),
                None => format!("Active Task: {}", python_str(task)),
            }),
        bullets(
            "Task Progress",
            newest(&context.task_progress, 15),
            |step| match step.as_object() {
                Some(step) => format!(
                    "{}: {} ({})",
                    field(step, "action", "?"),
                    field(step, "title", "?"),
                    field(step, "id", "?"),
                ),
                None => python_str(step),
            },
        ),
        (!context.initial_goal.is_empty())
            .then(|| format!("Original Goal: {}", preview(&context.initial_goal, 500))),
        (!context.unresolved_errors.is_empty())
            .then(|| format_unresolved_errors(&context.unresolved_errors)),
        bullets("Files Modified", &context.files_modified, String::clone),
        bullets(
            "Recent Commits",
            &context.git_commits[..context.git_commits.len().min(10)],
            |commit| match commit.as_object() {
                Some(commit) => {
                    let hash: String = field(commit, "hash", "").chars().take(7).collect();
                    format!("{hash} {}", field(commit, "message", ""))
                }
                None => python_str(commit),
            },
        ),
        bullets(
            "Recent Activity",
            newest(&context.recent_activity, 10),
            String::clone,
        ),
        bullets(
            "Key Decisions",
            context.key_decisions.as_deref().unwrap_or_default(),
            String::clone,
        ),
    ];
    let sections: Vec<_> = sections.into_iter().flatten().collect();
    sections.join("\n\n")
}

/// Render a summary prompt. A template with `{{`, `{%` or `{#` takes `{{ name }}` placeholders,
/// where an unknown name is empty. Any other template takes `{name}`, where an unknown name is an
/// error. Both accept less syntax than Python does, and a refusal names the template's `path`.
pub fn render_summary_prompt(
    path: &str,
    template: &str,
    context: &Map<String, Value>,
) -> Result<String, SummaryPromptError> {
    if template.is_empty() {
        return Err(SummaryPromptError::Empty);
    }
    let unsupported = || SummaryPromptError::UnsupportedTemplate {
        path: path.to_owned(),
    };
    let values = prompt_values(context);
    if ["{{", "{%", "{#"]
        .iter()
        .any(|open| template.contains(open))
    {
        render_jinja(template, &values).ok_or_else(unsupported)
    } else {
        render_format(template, &values, unsupported)
    }
}

type PromptValues<'a> = BTreeMap<&'a str, String>;

fn prompt_values(context: &Map<String, Value>) -> PromptValues<'_> {
    let mut values: PromptValues<'_> = SUMMARY_KEYS
        .iter()
        .map(|key| (*key, String::new()))
        .chain([("last_messages", "[]".to_owned())])
        .collect();
    for (key, value) in context {
        let text = match (key.as_str(), value) {
            ("turns" | "session", _) => continue,
            (_, Value::Null) => String::new(),
            (key, Value::Array(_) | Value::Object(_)) if !SUMMARY_KEYS.contains(&key) => {
                dumps2(&value.into())
            }
            _ => python_str(value),
        };
        values.insert(key, text);
    }
    values
}

/// `None` means syntax outside the accepted subset.
fn render_jinja(template: &str, values: &PromptValues<'_>) -> Option<String> {
    let template = template.replace("\r\n", "\n").replace('\r', "\n");
    let mut rest = template.strip_suffix('\n').unwrap_or(&template);
    let mut output = String::new();
    while let Some(open) = ["{{", "{%", "{#"]
        .iter()
        .filter_map(|open| rest.find(open))
        .min()
    {
        output.push_str(&rest[..open]);
        let (name, after) = rest[open..].strip_prefix("{{")?.split_once("}}")?;
        let name = name.trim_matches([' ', '\t']);
        let is_name = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_');
        if !is_name || JINJA_NAMES.contains(&name) {
            return None;
        }
        output.push_str(values.get(name).map_or("", String::as_str));
        rest = after;
    }
    output.push_str(rest);
    Some(output)
}

/// The first problem from the left decides the error.
fn render_format(
    template: &str,
    values: &PromptValues<'_>,
    unsupported: impl Fn() -> SummaryPromptError,
) -> Result<String, SummaryPromptError> {
    let failed = |reason: &str| {
        SummaryPromptError::Format(format!(
            "Failed to render summary prompt with format template: {reason}"
        ))
    };
    let mut output = String::new();
    let mut rest = template;
    while let Some(brace) = rest.find(['{', '}']) {
        output.push_str(&rest[..brace]);
        // A doubled `{` would have made this a Jinja template, so only `}` can be doubled here.
        if let Some(after) = rest[brace..].strip_prefix('}') {
            rest = after
                .strip_prefix('}')
                .ok_or_else(|| failed("Single '}' encountered in format string"))?;
            output.push('}');
            continue;
        }
        rest = &rest[brace + 1..];
        if rest.is_empty() {
            return Err(failed("Single '{' encountered in format string"));
        }
        let (name, after) = split_field(rest).map_err(failed)?;
        let name = name
            .filter(|name| !name.contains(['.', '[']))
            .filter(|name| !name.chars().all(|character| character.is_ascii_digit()))
            .ok_or_else(&unsupported)?;
        let value = values
            .get(name)
            .ok_or_else(|| SummaryPromptError::MissingPlaceholder(name.to_owned()))?;
        output.push_str(value);
        rest = after;
    }
    output.push_str(rest);
    Ok(output)
}

/// Split a replacement field off `text`, which starts after the field's `{`, with the errors of
/// Python's parser. The name is `None` when the field has a conversion or a format spec.
fn split_field(text: &str) -> Result<(Option<&str>, &str), &'static str> {
    let mut subscript = false;
    let mut name_end = None;
    for (index, character) in text.char_indices() {
        match character {
            ']' => subscript = false,
            _ if subscript => {}
            '[' => subscript = true,
            '{' => return Err("unexpected '{' in field name"),
            '}' => return Ok((Some(&text[..index]), &text[index + 1..])),
            ':' | '!' => {
                name_end = Some((index, character));
                break;
            }
            _ => {}
        }
    }
    let (index, separator) = name_end.ok_or("expected '}' before end of string")?;
    let mut rest = text[index + 1..].chars();
    if separator == '!' {
        rest.next()
            .ok_or("end of string while looking for conversion specifier")?;
        match rest.next() {
            Some('}') => return Ok((None, rest.as_str())),
            None | Some(':') => {}
            Some(_) => return Err("expected ':' after conversion specifier"),
        }
    }
    let mut depth = 1;
    while let Some(character) = rest.next() {
        match character {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Ok((None, rest.as_str()));
        }
    }
    Err("unmatched '{' in format spec")
}
