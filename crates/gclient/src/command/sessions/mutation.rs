use std::path::Path;
use std::time::Duration;

use gobby_core::json::{Json, PYTHON, dumps};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::{CommandError, OperatorClient, OperatorOutput, escape_terminal_text, stdout};
use crate::command::comms::Console;

const DELETE: &[&str] = &["api", "sessions", "operator", "delete"];
const TERMINATE: &[&str] = &[
    "api",
    "mcp",
    "gobby-sessions",
    "tools",
    "terminate_terminal",
];
const DEADLINE: Duration = Duration::from_secs(30);

pub(super) async fn delete(
    reference: &str,
    yes: bool,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    if !yes {
        let mut console = Console::stdin().map_err(error)?;
        match console.confirm("Are you sure you want to delete this session?") {
            Ok(true) => {}
            Ok(false) => return Ok(failed("Aborted!")),
            Err(stop) => return Ok(stop.into()),
        }
    }

    let project = client
        .resolve_project(cwd, None)
        .await
        .map_err(|e| error(e.message))?;
    let body = json!({"reference": reference});
    let reply = client
        .request(Method::POST, DELETE, &[], project.as_deref(), Some(&body))
        .await
        .map_err(transport_error)?;
    let detail = reply.body.as_ref().and_then(|body| body.get("detail"));
    if reply.status == StatusCode::NOT_FOUND {
        if detail
            .and_then(|detail| detail.get("code"))
            .and_then(Value::as_str)
            == Some("session_reference_not_found")
        {
            return Ok(OperatorOutput {
                exit: 1,
                ..OperatorOutput::default()
            });
        }
        if let Some(message) = detail.and_then(Value::as_str) {
            return Ok(failed(&escape_terminal_text(message)));
        }
    }
    if !reply.status.is_success() {
        return Err(match detail.and_then(Value::as_str) {
            Some(message) => error(message),
            None => http_error(reply.status, &reply.text),
        });
    }
    let id = reply
        .body
        .as_ref()
        .and_then(|body| body.get("session_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| error("Invalid session deletion response from Gobby daemon"))?;
    Ok(stdout(format!(
        "Deleted session: {}\n",
        escape_terminal_text(id)
    )))
}

pub(super) async fn terminate(
    reference: &str,
    as_json: bool,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let body = json!({"reference": reference});
    let reply = client
        .request_with_deadline(Method::POST, TERMINATE, &[], None, Some(&body), DEADLINE)
        .await
        .map_err(transport_error)?;
    if !reply.status.is_success() {
        return Err(http_error(reply.status, &reply.text));
    }
    let Some(outer) = reply.body else {
        let problem = serde_json::from_str::<Value>(&reply.text)
            .err()
            .map_or_else(|| "missing body".into(), |error| error.to_string());
        return Err(error(format!(
            "Invalid JSON response from Gobby daemon: {problem}"
        )));
    };
    if !outer.is_object() {
        return Err(error(
            "Invalid response from Gobby daemon for terminate_terminal: expected a JSON object",
        ));
    }
    let payload = outer
        .get("result")
        .filter(|value| value.is_object())
        .unwrap_or(&outer);
    if payload.get("success").and_then(Value::as_bool) == Some(false) {
        let reason = payload["error"]
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or("No failure reason was provided");
        let code = payload["error_code"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|code| format!(" ({code})"))
            .unwrap_or_default();
        return Err(error(format!(
            "Failed to terminate terminal: {reason}{code}"
        )));
    }
    if outer["success"].as_bool() != Some(true) {
        return Err(error(
            "Invalid response from Gobby daemon for terminate_terminal: missing boolean 'success'",
        ));
    }
    if as_json {
        let rendered = dumps(&Json::from(payload), PYTHON)
            .map_err(|_| error("Invalid JSON response from Gobby daemon"))?;
        return Ok(stdout(format!("{rendered}\n")));
    }
    let id = payload["terminal_id"].as_str().ok_or_else(|| {
        error("Invalid response from Gobby daemon for terminate_terminal: missing terminal_id")
    })?;
    Ok(stdout(format!(
        "Terminated terminal {}.\n",
        escape_terminal_text(id)
    )))
}

fn failed(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{message}\n"),
        ..OperatorOutput::default()
    }
}

fn error(message: impl std::fmt::Display) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {}", escape_terminal_text(&message.to_string())),
    }
}

fn transport_error(problem: CommandError) -> CommandError {
    match problem.message.as_str() {
        "daemon request failed" => error("Cannot connect to Gobby daemon. Is it running?"),
        "daemon request timed out" => {
            error("Timed out calling Gobby daemon: daemon request timed out")
        }
        message => error(message),
    }
}

fn http_error(status: StatusCode, text: &str) -> CommandError {
    error(format!("HTTP Error {}: {text}", status.as_u16()))
}
