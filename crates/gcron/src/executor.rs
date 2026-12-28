use std::time::{Duration, Instant};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::model::RunStatus;
use crate::output_files::{CaptureFacts, OutputFiles};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionResult {
    pub status: RunStatus,
    pub output: Option<String>,
    pub error: Option<String>,
}

pub fn normalize_handler_result(value: Value) -> ActionResult {
    match value {
        Value::Object(map) => {
            let output = mapping_output(&map);
            mapping_result(&map, output)
        }
        Value::String(text) => match serde_json::from_str::<Map<String, Value>>(&text) {
            Ok(map) => mapping_result(&map, text),
            Err(_) => completed(text),
        },
        Value::Null => completed(String::new()),
        other => completed(python_string(&other)),
    }
}

pub fn action_timeout(
    configured: Option<&Value>,
    default: Duration,
) -> Result<Duration, DomainError> {
    match configured {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .filter(|seconds| *seconds > 0.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .ok_or_else(|| {
                DomainError::new(
                    DomainErrorClass::Validation,
                    "action_config.timeout_seconds must be a positive finite number",
                )
            }),
    }
}

#[derive(Clone, Debug)]
pub struct ShellResult {
    pub action: ActionResult,
    pub capture: CaptureFacts,
}

pub const DEFAULT_SHELL_PIPE_DRAIN_GRACE_MS: u64 = 50;
pub const MAX_SHELL_PIPE_DRAIN_GRACE_MS: u64 = 250;

pub async fn run_shell(
    config: &Value,
    files: &OutputFiles,
    run_id: Uuid,
    stop: watch::Receiver<bool>,
) -> Result<ShellResult, DomainError> {
    run_shell_with_drain_grace(
        config,
        files,
        run_id,
        stop,
        Duration::from_millis(DEFAULT_SHELL_PIPE_DRAIN_GRACE_MS),
        watch::channel(None).1,
    )
    .await
}

pub async fn run_shell_with_drain_grace(
    config: &Value,
    files: &OutputFiles,
    run_id: Uuid,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
    stop_deadline: watch::Receiver<Option<Instant>>,
) -> Result<ShellResult, DomainError> {
    if drain_grace > Duration::from_millis(MAX_SHELL_PIPE_DRAIN_GRACE_MS) {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "invalid cron.shell_pipe_drain_grace_ms",
        ));
    }
    crate::shell::run(config, files, run_id, stop, drain_grace, stop_deadline).await
}

fn completed(output: String) -> ActionResult {
    ActionResult {
        status: RunStatus::Completed,
        output: Some(output),
        error: None,
    }
}

fn mapping_result(map: &Map<String, Value>, output: String) -> ActionResult {
    let status = map
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    let failed = map.get("success") == Some(&Value::Bool(false))
        || map.get("ok") == Some(&Value::Bool(false))
        || matches!(
            status.as_str(),
            "failed" | "failure" | "error" | "cancelled" | "canceled"
        );
    if failed {
        let error = map
            .get("error")
            .filter(|value| truthy(value))
            .or_else(|| map.get("message").filter(|value| truthy(value)))
            .map_or_else(|| output.clone(), python_string);
        ActionResult {
            status: RunStatus::Failed,
            output: Some(output),
            error: Some(error),
        }
    } else {
        completed(output)
    }
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn mapping_output(map: &Map<String, Value>) -> String {
    let mut keys = map.keys().collect::<Vec<_>>();
    keys.sort_unstable();
    let fields = keys
        .into_iter()
        .map(|key| format!("{}: {}", json_string(key), python_json(&map[key])));
    format!("{{{}}}", fields.collect::<Vec<_>>().join(", "))
}

fn python_json(value: &Value) -> String {
    match value {
        Value::Object(map) => mapping_output(map),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_json).collect::<Vec<_>>().join(", ")
        ),
        Value::String(text) => json_string(text),
        other => other.to_string(),
    }
}

fn json_string(text: &str) -> String {
    use std::fmt::Write;

    let mut escaped = String::with_capacity(text.len() + 2);
    for character in Value::String(text.to_owned()).to_string().chars() {
        if character.is_ascii() && character != '\u{7f}' {
            escaped.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(escaped, "\\u{unit:04x}").expect("String writes cannot fail");
            }
        }
    }
    escaped
}

pub(crate) fn python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python_repr(other),
    }
}

fn python_repr(value: &Value) -> String {
    python_repr_with_strings(value, &python_quote)
}

pub(crate) fn python_repr_with_strings(value: &Value, render: &impl Fn(&str) -> String) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => render(text),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| python_repr_with_strings(item, render))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => {
            let fields = map.iter().map(|(key, value)| {
                format!(
                    "{}: {}",
                    render(key),
                    python_repr_with_strings(value, render)
                )
            });
            format!("{{{}}}", fields.collect::<Vec<_>>().join(", "))
        }
        other => other.to_string(),
    }
}

pub(crate) fn python_quote(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for character in text.chars() {
        match character {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            same if same == quote => {
                result.push('\\');
                result.push(same);
            }
            control if control.is_control() => {
                result.push_str(&format!("\\x{:02x}", control as u32));
            }
            other => result.push(other),
        }
    }
    result.push(quote);
    result
}
