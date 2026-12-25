use std::fmt::Write;

use chrono::{DateTime, Utc};
use gobby_runtime::classifier::shlex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{ProgressEvent, ProgressKind};

const PASSIVE_WAITS: &[&str] = &["wait_for_output", "wait_for_agent", "wait_agent", "wait"];
const READ_ONLY_PREFIXES: &[&str] = &[
    "list",
    "get",
    "search",
    "read",
    "wait",
    "can_",
    "check",
    "describe",
    "evaluate",
    "fetch",
    "peek",
    "preview",
    "query",
    "recommend",
    "resolve",
    "show",
    "status",
];
const MUTATING_EXCEPTIONS: &[&str] = &["check_and_fix", "status_update"];

pub fn classify_tool_start(
    tool_name: &str,
    arguments: &Value,
    now: DateTime<Utc>,
) -> ProgressEvent {
    tool_event(tool_name, arguments, None, now)
}

pub fn classify_tool_call(
    tool_name: &str,
    arguments: &Value,
    result: &Value,
    now: DateTime<Utc>,
) -> ProgressEvent {
    tool_event(tool_name, arguments, Some(result), now)
}

fn tool_event(
    tool_name: &str,
    arguments: &Value,
    result: Option<&Value>,
    now: DateTime<Utc>,
) -> ProgressEvent {
    let canonical = canonical_name(tool_name);
    let inner = arguments["tool_name"]
        .as_str()
        .filter(|name| !name.is_empty());
    let proxy_call = canonical == "call_tool" || canonical.ends_with("__call_tool");
    let effective = if proxy_call {
        inner.unwrap_or(canonical)
    } else {
        canonical
    };
    let passive = is_passive_wait(effective) || is_passive_call(canonical, arguments);
    let fields = arguments.as_object().cloned().unwrap_or_default();
    let keys: Vec<_> = fields.keys().collect();
    let mut details = json!({
        "tool_args_keys": keys,
        "tool_args_fingerprint": fingerprint(fields),
        "effective_tool_name": effective,
        "is_passive_wait": passive,
    });
    let kind = match result {
        None => ProgressKind::ToolStarted,
        Some(result) => {
            details["result_type"] = json!(result_type(result));
            match canonical {
                "Edit" | "Write" | "NotebookEdit" => ProgressKind::FileModified,
                "Read" | "Glob" | "Grep" => ProgressKind::FileRead,
                "Bash" => classify_shell(arguments["command"].as_str().unwrap_or_default(), result),
                _ if proxy_call && inner.is_some_and(|name| !is_read_only(name)) => {
                    if mcp_failed(result) {
                        ProgressKind::ToolCall
                    } else {
                        ProgressKind::McpMutation
                    }
                }
                _ => ProgressKind::ToolCall,
            }
        }
    };
    ProgressEvent {
        kind,
        tool_name: Some(tool_name.to_owned()),
        details,
        recorded_at: now,
    }
}

fn canonical_name(tool_name: &str) -> &str {
    match tool_name {
        "Bash"
        | "bash"
        | "shell"
        | "run_command"
        | "run_shell_command"
        | "RunShellCommand"
        | "ShellTool"
        | "commandExecution"
        | "exec_command"
        | "functions.exec_command" => "Bash",
        _ => tool_name,
    }
}

fn normalized_identity(name: &str) -> String {
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase()
}

fn is_passive_wait(name: &str) -> bool {
    let name = normalized_identity(name);
    PASSIVE_WAITS.iter().any(|leaf| {
        if name == *leaf {
            return true;
        }
        let Some(prefix) = name.strip_suffix(leaf) else {
            return false;
        };
        let namespace = prefix.strip_suffix('_').unwrap_or(prefix);
        namespace == "collaboration"
            || namespace == "functions"
            || namespace.ends_with("_collaboration")
            || namespace.ends_with("_functions")
    })
}

fn is_passive_call(canonical: &str, arguments: &Value) -> bool {
    if canonical == "Bash" {
        let command = arguments["command"]
            .as_str()
            .or_else(|| arguments["cmd"].as_str());
        return command.is_some_and(is_sleep_command);
    }
    matches!(
        normalized_identity(canonical).as_str(),
        "write_stdin" | "functions_write_stdin"
    ) && arguments["chars"].as_str() == Some("")
}

fn is_sleep_command(command: &str) -> bool {
    let mut tokens = command.split_whitespace();
    if tokens.next() != Some("sleep") {
        return false;
    }
    let Some(duration) = tokens.next() else {
        return false;
    };
    let duration = duration.strip_suffix(['s', 'm', 'h']).unwrap_or(duration);
    let mut parts = duration.split('.');
    let digits = |part: &str| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit());
    parts.next().is_some_and(digits)
        && parts.next().is_none_or(digits)
        && parts.next().is_none()
        && tokens.next().is_none()
}

fn fingerprint(fields: Map<String, Value>) -> String {
    let mut value = Value::Object(fields);
    value.sort_all_objects();
    // Python's compact JSON encoder escapes non-ASCII code points as UTF-16 units.
    let mut json_ascii = String::new();
    for unit in value.to_string().encode_utf16() {
        if unit <= 0x7f {
            json_ascii.push(char::from(unit as u8));
        } else {
            let _ = write!(json_ascii, "\\u{unit:04x}");
        }
    }
    let digest = Sha256::digest(json_ascii.as_bytes());
    format!(
        "{:016x}",
        u64::from_be_bytes(digest[..8].try_into().expect("SHA-256 prefix"))
    )
}

fn result_type(result: &Value) -> Option<&'static str> {
    match result {
        Value::Null | Value::Bool(false) => None,
        Value::Bool(true) => Some("bool"),
        Value::Number(number) if number.as_f64() == Some(0.0) => None,
        Value::Number(number) if number.is_f64() => Some("float"),
        Value::Number(_) => Some("int"),
        Value::String(text) => (!text.is_empty()).then_some("str"),
        Value::Array(items) => (!items.is_empty()).then_some("list"),
        Value::Object(fields) => (!fields.is_empty()).then_some("dict"),
    }
}

fn classify_shell(command: &str, result: &Value) -> ProgressKind {
    let tokens = shlex::split(command)
        .unwrap_or_else(|_| command.split_whitespace().map(str::to_owned).collect());
    let contains = |word| tokens.iter().any(|token| token == word);
    let sequence = |left, right| {
        tokens
            .windows(2)
            .any(|pair| pair[0] == left && pair[1] == right)
    };
    let text = result
        .as_str()
        .map_or_else(|| result.to_string(), str::to_owned);
    let lower = text.to_lowercase();
    let failed = indicates_failure(&lower);
    if sequence("git", "commit") {
        ProgressKind::CommitCreated
    } else if contains("pytest") || sequence("npm", "test") || sequence("cargo", "test") {
        if failed {
            ProgressKind::TestFailed
        } else if lower.contains("passed") || text.contains("OK") {
            ProgressKind::TestPassed
        } else {
            ProgressKind::ToolCall
        }
    } else if contains("build") || contains("compile") {
        if failed {
            ProgressKind::BuildFailed
        } else if lower.contains("succeeded") || lower.contains("successfully") {
            ProgressKind::BuildSucceeded
        } else {
            ProgressKind::ToolCall
        }
    } else {
        ProgressKind::ToolCall
    }
}

fn indicates_failure(lower: &str) -> bool {
    [
        "failed",
        "failure",
        "error",
        "not successful",
        "unsuccessful",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_read_only(name: &str) -> bool {
    fn matches_prefix(name: &str, prefix: &str) -> bool {
        name == prefix
            || if prefix.ends_with('_') {
                name.starts_with(prefix)
            } else {
                name.strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with('_'))
            }
    }
    !MUTATING_EXCEPTIONS
        .iter()
        .any(|prefix| matches_prefix(name, prefix))
        && READ_ONLY_PREFIXES
            .iter()
            .any(|prefix| matches_prefix(name, prefix))
}

fn mcp_failed(result: &Value) -> bool {
    let parsed;
    let payload = if let Some(text) = result.as_str() {
        parsed = match serde_json::from_str(text) {
            Ok(payload) => payload,
            Err(_) => return indicates_failure(&text.to_lowercase()),
        };
        &parsed
    } else {
        result
    };
    match payload["success"].as_bool() {
        Some(success) => !success,
        None => {
            result_type(&payload["error"]).is_some() || result_type(&payload["errors"]).is_some()
        }
    }
}
