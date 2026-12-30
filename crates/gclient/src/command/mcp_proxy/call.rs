use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};

use super::super::{daemon_probe::HEALTH_PATH, operator::escape_terminal_multiline};
use super::{
    cwd_project, escape_terminal_text, printed, reply_body, shown, status_error, Arguments,
    CommandError, OperatorClient, OperatorOutput,
};

const CALL_DEADLINE: Duration = Duration::from_secs(30);

pub(super) async fn run(
    cwd: &Path,
    client: &OperatorClient,
    call: &Arguments<'_>,
) -> Result<OperatorOutput, CommandError> {
    let mut payload = json!({
        "server_name": call.positions[0],
        "tool_name": call.positions[1],
        "arguments": tool_arguments(call)?,
    });
    let raw = call.has("--raw");
    if raw {
        payload["offload"] = Value::Bool(false);
    }
    let health = client
        .request(Method::GET, HEALTH_PATH, &[], None, None)
        .await?;
    if health.status != StatusCode::OK {
        return Err(CommandError {
            code: 1,
            message: status_error(health.status),
        });
    }
    if let Some(project) = cwd_project(cwd, client).await? {
        payload["project_id"] = Value::String(project);
    }
    let reply = client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "tools", "call"],
            &[],
            None,
            Some(&payload),
            CALL_DEADLINE,
        )
        .await?;
    let body = reply_body(reply)?;
    if raw {
        return OperatorOutput::json(&body);
    }
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(CommandError {
            code: 1,
            message: shown(body.get("error"), "Unknown error"),
        });
    }
    let content = body.get("result").unwrap_or(&body);
    match content.as_str() {
        Some(text) => Ok(printed(format!("{}\n", escape_terminal_multiline(text)))),
        None => OperatorOutput::json(content),
    }
}

fn tool_arguments(call: &Arguments<'_>) -> Result<Map<String, Value>, CommandError> {
    let mut arguments = match call.value("--json-args") {
        Some(value) => serde_json::from_str(value).map_err(|_| CommandError {
            code: 1,
            message: "Invalid JSON arguments: expected a JSON object".to_owned(),
        })?,
        None => Map::new(),
    };
    for arg in call.values("--arg") {
        let (key, value) = arg.split_once('=').ok_or_else(|| CommandError {
            code: 1,
            message: format!(
                "Invalid argument format '{}'. Use key=value",
                escape_terminal_text(arg)
            ),
        })?;
        let value = serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()));
        arguments.insert(key.to_owned(), value);
    }
    Ok(arguments)
}
