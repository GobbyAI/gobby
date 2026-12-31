//! Read and update the daemon's public configuration values.

use std::fmt::Write as _;

use gobby_core::json::{dumps, Json, COMPACT};
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};

use super::operator::{
    escape_terminal_text, status_error, OperatorClient, OperatorOutput, OperatorReply,
};
use super::operator_dispatch::OperatorContext;
use super::CommandError;

pub(super) const VALUES: &[&str] = &["api", "config", "values"];
const USAGE: &str = concat!(
    "Usage: gobby config get KEY [--json]\n",
    "       gobby config set KEY [--json] [--] VALUE\n",
);
const HELP: &str = "\nVALUE is visible in the process list. Use `gobby secrets set` for secrets.\n";

enum ConfigCommand<'a> {
    Get(&'a str),
    Set(&'a str, &'a str),
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    if matches!(arguments, [flag] if flag == "--help" || flag == "-h")
        || matches!(arguments, [verb, flag] if matches!(verb.as_str(), "get" | "set") && (flag == "--help" || flag == "-h"))
    {
        return OperatorOutput {
            stdout: format!("{USAGE}{HELP}"),
            ..OperatorOutput::default()
        };
    }
    execute(arguments, context)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

fn parse(arguments: &[String]) -> Result<(ConfigCommand<'_>, bool), CommandError> {
    let usage = || CommandError::usage(USAGE.trim_end());
    let (verb, rest) = arguments.split_first().ok_or_else(usage)?;
    let mut words = Vec::new();
    let mut json_format = false;
    let mut options = true;
    for argument in rest.iter().map(String::as_str) {
        match argument {
            "--" if options => options = false,
            "--json" if options && !json_format => json_format = true,
            value if options && value.starts_with('-') => return Err(usage()),
            value => words.push(value),
        }
    }
    let command = match (verb.as_str(), words.as_slice()) {
        ("get", [key]) => ConfigCommand::Get(key),
        ("set", [key, value]) => ConfigCommand::Set(key, value),
        _ => return Err(usage()),
    };
    Ok((command, json_format))
}

async fn execute(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let (command, json_format) = parse(arguments)?;
    let client = context.client()?;
    match command {
        ConfigCommand::Get(key) => get(&client, key, json_format).await,
        ConfigCommand::Set(key, value) => set(&client, key, value, json_format).await,
    }
}

async fn read_values(client: &OperatorClient) -> Result<Value, CommandError> {
    reply_json(client.request(Method::GET, VALUES, &[], None, None).await?)
}

async fn get(
    client: &OperatorClient,
    key: &str,
    json_format: bool,
) -> Result<OperatorOutput, CommandError> {
    let snapshot = read_values(client).await?;
    let desired = at_key(&snapshot["desired"], key).ok_or_else(|| {
        failure(format!(
            "unknown or non-public key {}",
            escape_terminal_text(key)
        ))
    })?;
    let active = at_key(&snapshot["active"], key).unwrap_or(&Value::Null);
    let descendant = format!("{key}.");
    let matches = |other: &str| other == key || other.starts_with(&descendant);
    let pending: Vec<_> = strings(&snapshot["pending_restart_keys"])
        .filter(|key| matches(key))
        .collect();
    let failed: Map<_, _> = snapshot["failed_live_keys"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| matches(key))
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect();

    if json_format {
        return OperatorOutput::json(&json!({
            "key": key, "desired": desired, "active": active,
            "pending_restart": pending, "failed_live": failed,
        }));
    }

    let mut stdout = format!("{}\n", compact_json(desired)?);
    if active != desired {
        let _ = writeln!(stdout, "active: {}", compact_json(active)?);
    }
    append_keys(&mut stdout, "pending_restart", pending.into_iter());
    append_keys(
        &mut stdout,
        "failed_live",
        failed.keys().map(String::as_str),
    );
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

fn at_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.')
        .try_fold(value, |value, part| value.get(part))
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

async fn set(
    client: &OperatorClient,
    key: &str,
    raw_value: &str,
    json_format: bool,
) -> Result<OperatorOutput, CommandError> {
    let value = serde_json::from_str(raw_value).unwrap_or_else(|_| Value::from(raw_value));
    let mut reply = patch(client, key, &value).await?;
    if revision_conflict(&reply) {
        reply = patch(client, key, &value).await?;
        if revision_conflict(&reply) {
            return Err(failure("changed concurrently; re-run"));
        }
    }
    if reply.status == StatusCode::INTERNAL_SERVER_ERROR
        && error_code(&reply) == Some("persistence_indeterminate")
    {
        return Err(failure("outcome unknown; re-read before retrying"));
    }
    if reply.status.is_server_error() {
        return Err(unknown_patch(&status_error(reply.status)));
    }
    if reply.status.is_success() && reply.body.is_none() {
        return Err(unknown_patch("could not read configuration response"));
    }
    if reply.status == StatusCode::FORBIDDEN
        && error_code(&reply) == Some("secret_key_requires_secrets_route")
    {
        return Err(failure(
            "secret_key_requires_secrets_route: use `gobby secrets set` for secrets",
        ));
    }
    if let (StatusCode::UNPROCESSABLE_ENTITY, Some(details)) =
        (reply.status, structured_error(&reply))
    {
        return Err(validation_error(details));
    }
    let result = reply_json(reply)?;
    if !is_commit_receipt(&result) {
        return Err(unknown_patch("invalid configuration acknowledgement"));
    }
    render_applied(&result, json_format)
}

async fn patch(
    client: &OperatorClient,
    key: &str,
    value: &Value,
) -> Result<OperatorReply, CommandError> {
    let revision = read_values(client).await?["revision"]
        .as_u64()
        .ok_or_else(|| failure("daemon returned no configuration revision"))?;
    let body = json!({"expected_revision": revision, "values": { (key): value }});
    client
        .request(Method::PATCH, VALUES, &[], None, Some(&body))
        .await
        .map_err(|error| unknown_patch(&error.message))
}

fn unknown_patch(reason: &str) -> CommandError {
    failure(format!(
        "{reason}; outcome unknown; re-read before retrying"
    ))
}

pub(super) fn is_commit_receipt(result: &Value) -> bool {
    let is_string_array = |value: &Value| {
        value
            .as_array()
            .is_some_and(|values| values.iter().all(Value::is_string))
    };
    result["committed"] == true
        && result["revision"].is_u64()
        && result["apply_status"]
            .as_str()
            .is_some_and(|status| !status.is_empty())
        && is_string_array(&result["changed_keys"])
        && is_string_array(&result["pending_restart_keys"])
        && result["failed_live_keys"].is_object()
}

fn render_applied(result: &Value, json_format: bool) -> Result<OperatorOutput, CommandError> {
    let changed: Vec<_> = strings(&result["changed_keys"]).collect();
    let mut output = if json_format {
        OperatorOutput::json(result)?
    } else {
        let status = result["apply_status"].as_str().unwrap_or("unknown");
        let mut stdout = format!("apply_status: {}\n", escape_terminal_text(status));
        let _ = writeln!(stdout, "changed_keys: {}", compact_json(&json!(changed))?);
        append_keys(
            &mut stdout,
            "pending_restart",
            strings(&result["pending_restart_keys"]),
        );
        OperatorOutput {
            stdout,
            ..OperatorOutput::default()
        }
    };
    if let Some(failed) = result["failed_live_keys"].as_object() {
        let (changed_failed, other_failed): (Vec<_>, Vec<_>) = failed
            .keys()
            .map(String::as_str)
            .partition(|key| changed.contains(key));
        output.exit = i32::from(!changed_failed.is_empty());
        append_keys(
            &mut output.stderr,
            "failed_live",
            changed_failed.into_iter(),
        );
        append_keys(
            &mut output.stderr,
            "warning: failed_live",
            other_failed.into_iter(),
        );
    }
    Ok(output)
}

fn append_keys<'a>(text: &mut String, label: &str, keys: impl Iterator<Item = &'a str>) {
    let keys = keys.collect::<Vec<_>>();
    if !keys.is_empty() {
        let _ = writeln!(text, "{label}: {}", escape_terminal_text(&keys.join(", ")));
    }
}

pub(super) fn revision_conflict(reply: &OperatorReply) -> bool {
    reply.status == StatusCode::CONFLICT && error_code(reply) == Some("revision_conflict")
}

fn structured_error(reply: &OperatorReply) -> Option<&Value> {
    let body = reply.body.as_ref()?;
    body.get("error")
        .filter(|error| error.is_object())
        .or_else(|| body.get("detail").filter(|detail| detail.is_object()))
}

fn error_code(reply: &OperatorReply) -> Option<&str> {
    structured_error(reply).or(reply.body.as_ref())?["code"].as_str()
}

fn validation_error(details: &Value) -> CommandError {
    let code = details["code"].as_str().unwrap_or("validation_error");
    let message = details["message"]
        .as_str()
        .unwrap_or("configuration refused");
    let path = strings(&details["path"]).collect::<Vec<_>>().join(".");
    let mut output = format!(
        "{}: {}",
        escape_terminal_text(code),
        escape_terminal_text(message)
    );
    if !path.is_empty() {
        let _ = write!(output, " (path {})", escape_terminal_text(&path));
    }
    if let Some(action) = details["action"].as_str() {
        let _ = write!(output, "\naction: {}", escape_terminal_text(action));
    }
    failure(output)
}

fn reply_json(mut reply: OperatorReply) -> Result<Value, CommandError> {
    if reply.status.is_server_error() {
        return Err(failure(status_error(reply.status)));
    }
    if !reply.status.is_success() {
        if let Some(details) = reply
            .body
            .as_mut()
            .and_then(|body| body.get_mut("error"))
            .filter(|error| error.is_object())
        {
            reply.body = Some(details.take());
        }
    }
    reply.into_json()
}

fn failure(message: impl Into<String>) -> CommandError {
    CommandError {
        code: 1,
        message: message.into(),
    }
}

fn compact_json(value: &Value) -> Result<String, CommandError> {
    dumps(&Json::from(value), COMPACT).map_err(|_| failure("could not serialize configuration"))
}
