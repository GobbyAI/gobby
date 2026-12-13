use serde_json::{Map, Value};

use super::claude_records::py_string;
use super::parser::{dump_json, text, truthy};

#[derive(Debug, PartialEq, Eq)]
pub struct CommandExecutionOutcome {
    pub command: String,
    pub exit_code: Option<i64>,
    pub success: Option<bool>,
    pub output: String,
    pub cwd: Option<String>,
}

pub fn normalize_command_execution(item: &Value) -> Option<CommandExecutionOutcome> {
    if item.get("type")?.as_str()? != "CommandExecution" {
        return None;
    }
    let argv: Vec<_> = item
        .get("command")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let command = match argv.as_slice() {
        [] => return None,
        [prefix @ .., "-c" | "-lc", script] if !prefix.is_empty() => (*script).to_owned(),
        _ => argv
            .iter()
            .map(|part| shell_quote(part))
            .collect::<Vec<_>>()
            .join(" "),
    };
    let exit_code = item.get("exit_code").and_then(Value::as_i64);
    let output = item
        .get("aggregated_output")
        .and_then(Value::as_str)
        .map_or_else(
            || {
                ["stdout", "stderr"]
                    .into_iter()
                    .filter_map(|key| item.get(key)?.as_str())
                    .collect()
            },
            str::to_owned,
        );
    Some(CommandExecutionOutcome {
        command,
        exit_code,
        success: exit_code.map(|code| code == 0),
        output,
        cwd: item.get("cwd").and_then(Value::as_str).and_then(item_cwd),
    })
}

fn shell_quote(part: &str) -> String {
    if !part.is_empty()
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
    {
        return part.to_owned();
    }
    format!("'{}'", part.replace('\'', "'\"'\"'"))
}

fn item_cwd(value: &str) -> Option<String> {
    let cleaned = value
        .trim_start_matches(|c| c <= ' ')
        .replace(['\t', '\r', '\n'], "");
    let path = match cleaned.split_once(':') {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => {
            let path = rest.split(['?', '#']).next()?;
            if let Some(authority_and_path) = path.strip_prefix("//") {
                let (authority, _) = authority_and_path.split_once('/')?;
                if !authority.is_empty() {
                    return None;
                }
                percent_decode(authority_and_path)
            } else {
                percent_decode(path)
            }
        }
        _ => value.to_owned(),
    };
    path.starts_with('/').then_some(path)
}

fn percent_decode(path: &str) -> String {
    let mut bytes = path.bytes().peekable();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut digits = bytes.clone();
            let digit = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
            if let (Some(high), Some(low)) =
                (digits.next().and_then(digit), digits.next().and_then(digit))
            {
                decoded.push(high * 16 + low);
                bytes = digits;
                continue;
            }
        }
        decoded.push(byte);
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub(super) fn mcp_item_failure(item: &Map<String, Value>) -> Option<Value> {
    let raw = item.get("result").unwrap_or(&Value::Null);
    if let Some(error) = raw.get("Err") {
        return Some(Value::from(failure_text(error)));
    }
    let mut result = parse_json(raw.get("Ok").unwrap_or(raw));
    for _ in 0..8 {
        if result.is_array() {
            let Some(parsed) = mcp_content(&result) else {
                break;
            };
            result = parsed;
            continue;
        }
        let nested = result.get("result");
        let structured = result
            .get("structuredContent")
            .filter(|value| !value.is_null())
            .or_else(|| {
                nested?
                    .get("structuredContent")
                    .filter(|value| !value.is_null())
            });
        if let Some(structured) = structured {
            result = structured.clone();
            break;
        }
        if let Some(content) = result
            .get("content")
            .and_then(mcp_content)
            .or_else(|| nested?.get("content").and_then(mcp_content))
        {
            result = content;
            break;
        }
        let Some(output) = result.get("output").and_then(parse_object) else {
            break;
        };
        result = output;
    }
    let failure = structured_failure(&result).or_else(|| {
        (text(item, "status") == Some("failed")).then(|| {
            let reason = failure_text(&result);
            if reason.is_empty() {
                "failed".into()
            } else {
                reason
            }
        })
    });
    failure.map(Value::from)
}

fn parse_json(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_else(|| value.clone())
}

fn parse_object(value: &Value) -> Option<Value> {
    let parsed: Value = serde_json::from_str(value.as_str()?).ok()?;
    parsed.is_object().then_some(parsed)
}

fn mcp_content(value: &Value) -> Option<Value> {
    value.as_array()?.iter().find_map(|block| {
        if block.get("type")?.as_str()? != "text" {
            return None;
        }
        parse_object(block.get("text")?)
    })
}

fn structured_failure(value: &Value) -> Option<String> {
    let raw = value.as_object()?;
    if ["is_error", "isError"]
        .into_iter()
        .any(|key| raw.get(key).and_then(Value::as_bool) == Some(true))
        || raw.get("success").and_then(Value::as_bool) == Some(false)
    {
        let detail = ["error", "message"]
            .into_iter()
            .find_map(|key| raw.get(key).filter(|value| truthy(value)));
        return Some(failure_text(detail.unwrap_or(value)));
    }
    structured_failure(&parse_json(raw.get("result")?))
}

fn failure_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(object) => ["error", "message", "detail"]
            .into_iter()
            .find_map(|key| text(object, key).filter(|text| !text.is_empty()))
            .map_or_else(
                || {
                    dump_json(
                        value,
                        gobby_core::json::Style {
                            sort_keys: true,
                            ..gobby_core::json::PYTHON
                        },
                    )
                },
                str::to_owned,
            ),
        _ => py_string(value),
    }
}
