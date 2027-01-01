//! Native operator commands for pipeline definitions and submissions.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use gobby_core::project::{find_project_root, read_project_id};
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput, OperatorReply};
use super::operator_dispatch::OperatorContext;

mod import;
#[cfg(test)]
mod tests;

const GROUP: Click<'_> = Click {
    command: "pipelines",
    usage: "Usage: gobby pipelines [OPTIONS] COMMAND [ARGS]...\n",
};
const DEFINITIONS: &[&str] = &["api", "pipelines", "definitions"];
const RUN_DEADLINE: Duration = Duration::from_secs(300);
const CATALOG_DEADLINE: Duration = Duration::from_secs(5);

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, arguments) = match GROUP.subcommand(arguments,
        "Manage pipeline definitions and executions.\n\nCommands:\n  list\n  run\n  approve\n  reject\n  import") {
        Ok(command) => command,
        Err(output) => return output,
    };
    let (position, option, short, help) = match verb {
        "list" => ("", "--tag", None, "List available pipeline definitions."),
        "run" => ("[NAME]", "--input", Some("-i"), "Run a pipeline."),
        "approve" => ("TOKEN", "", None, "Approve a waiting pipeline step."),
        "reject" => ("TOKEN", "", None, "Reject a waiting pipeline step."),
        "import" => (
            "PATH",
            "--output",
            Some("-o"),
            "Import an external pipeline definition.",
        ),
        _ => return GROUP.unknown_command(verb),
    };
    let command = format!("pipelines {verb}");
    let usage = if position.is_empty() {
        format!("Usage: gobby {command} [OPTIONS]\n")
    } else {
        format!("Usage: gobby {command} [OPTIONS] {position}\n")
    };
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let options = [ValueOption {
        long: option,
        short,
    }];
    let options = if option.is_empty() {
        &options[..0]
    } else {
        &options[..]
    };
    let flags: &[&str] = if verb == "import" { &[] } else { &["--json"] };
    let parsed = match click.parse(arguments, flags, options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return click.help(help);
    }
    let position = match verb {
        "list" => &[][..],
        "run" if parsed.positions.first().is_none_or(|name| name.is_empty()) => {
            return failure("Pipeline name is required.")
        }
        "run" => &["NAME"][..],
        "import" => &["PATH"][..],
        _ => &["TOKEN"][..],
    };
    if let Err(output) = click.exact_positions(&parsed.positions, position) {
        return output;
    }
    let argument = parsed.positions.first().copied().unwrap_or_default();
    if verb == "import" {
        return import::run(context, argument, parsed.value("--output")).await;
    }
    if matches!(verb, "approve" | "reject") && !valid_token(argument) {
        return failure("Invalid pipeline approval token.");
    }
    let as_json = parsed.has("--json");
    if matches!(verb, "approve" | "reject") {
        let Ok(client) = context.client() else {
            return unavailable();
        };
        return decide(&client, verb, argument, as_json).await;
    }
    let project = find_project_root(&context.cwd).and_then(|root| read_project_id(&root).ok());
    let project = project.as_deref();
    if verb == "list" {
        return match catalog(context, project).await {
            Ok(rows) => render_catalog(
                definitions(&rows, project, true).into_values(),
                parsed.value("--tag"),
                as_json,
            ),
            Err(output) => output,
        };
    }
    let Ok(client) = context.client() else {
        return unavailable();
    };
    let mut query = Vec::new();
    if let Some(project) = project {
        query.push(("project_id", project));
    }
    let rows = match client
        .request(Method::GET, DEFINITIONS, &query, None, None)
        .await
    {
        Ok(reply) => match reply.into_json() {
            Ok(body) => body,
            Err(error) => {
                return failure(&format!(
                    "Pipeline catalog request failed in daemon: {}",
                    error.message
                ))
            }
        },
        Err(_) => return unavailable(),
    };
    let Some(rows) = definition_rows(rows) else {
        return invalid_daemon_catalog();
    };
    let definitions = definitions(&rows, project, false);
    let Some(definition) = definitions.get(argument) else {
        return failure(&format!("Pipeline '{argument}' not found."));
    };
    if !definition.enabled {
        return failure(&format!("Pipeline '{argument}' is disabled."));
    }
    let mut inputs = Map::new();
    for input in parsed.values("--input") {
        let Some((key, value)) = input.split_once('=') else {
            return failure(&format!("Input must be in 'key=value' format: {input}"));
        };
        inputs.insert(
            key.trim().to_owned(),
            Value::String(value.trim().to_owned()),
        );
    }
    let body =
        json!({"name": argument, "inputs": inputs, "project_id": project.unwrap_or_default()});
    submit_run(&client, &body, RUN_DEADLINE, as_json).await
}

async fn catalog(
    context: &OperatorContext,
    project: Option<&str>,
) -> Result<Vec<Value>, OperatorOutput> {
    let Ok(client) = context.client() else {
        return offline_catalog(context, project).await;
    };
    let mut query = vec![("enabled", "true")];
    if let Some(project) = project {
        query.push(("project_id", project));
    }
    let response = match client
        .send(
            Method::GET,
            DEFINITIONS,
            &query,
            None,
            None,
            CATALOG_DEADLINE,
        )
        .await
    {
        Ok(response) => response,
        Err(error) if error.code == 3 => return offline_catalog(context, project).await,
        Err(error) => return Err(failure(&error.message)),
    };
    let status = response.status();
    let reply = OperatorClient::read_reply(response).await;
    if status != StatusCode::OK {
        let reason = reply
            .ok()
            .and_then(|reply| reply.into_json().err())
            .map_or_else(
                || format!("HTTP {}", status.as_u16()),
                |error| error.message,
            );
        return Err(failure(&format!(
            "Pipeline catalog request failed in daemon: {reason}"
        )));
    }
    let Ok(reply) = reply else {
        return offline_catalog(context, project).await;
    };
    let body = reply.into_json().map_err(|error| {
        failure(&format!(
            "Pipeline catalog request failed in daemon: invalid response: {}",
            error.message,
        ))
    })?;
    definition_rows(body).ok_or_else(invalid_daemon_catalog)
}

async fn offline_catalog(
    context: &OperatorContext,
    project: Option<&str>,
) -> Result<Vec<Value>, OperatorOutput> {
    let daemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
    let mut arguments = vec!["pipeline-catalog"];
    if let Some(project) = project {
        arguments.extend(["--project-id", project]);
    }
    let home = context.gobby_home.to_string_lossy();
    let reply = daemon
        .read(arguments, &[("GOBBY_HOME", &home)])
        .await
        .map_err(OperatorOutput::from_error)?;
    if reply.exit != 0 {
        return Err(failure("Could not read the installed pipeline catalog."));
    }
    let body = serde_json::from_slice(&reply.stdout)
        .map_err(|_| failure("The installed pipeline catalog returned an invalid response."))?;
    definition_rows(body)
        .ok_or_else(|| failure("The installed pipeline catalog returned an invalid response."))
}

fn definition_rows(mut body: Value) -> Option<Vec<Value>> {
    match body.get_mut("definitions")?.take() {
        Value::Array(rows) if rows.iter().all(Value::is_object) => Some(rows),
        _ => None,
    }
}

fn invalid_daemon_catalog() -> OperatorOutput {
    failure("Pipeline catalog request failed in daemon: invalid response: expected a definitions array of objects.")
}

fn definitions<'a>(
    rows: &'a [Value],
    project: Option<&str>,
    enabled_only: bool,
) -> BTreeMap<&'a str, Definition<'a>> {
    let mut definitions: BTreeMap<&str, Definition<'_>> = BTreeMap::new();
    for row in rows
        .iter()
        .filter_map(|row| Definition::parse(row, project))
    {
        if (!enabled_only || row.enabled)
            && (row.is_project
                || !definitions
                    .get(row.name)
                    .is_some_and(|prior| prior.is_project))
        {
            definitions.insert(row.name, row);
        }
    }
    definitions
}

struct Definition<'a> {
    name: &'a str,
    id: &'a str,
    is_project: bool,
    enabled: bool,
    priority: i64,
    tags: &'a [Value],
    body: Value,
}

impl<'a> Definition<'a> {
    fn parse(row: &'a Value, project: Option<&str>) -> Option<Self> {
        let scope = row["project_id"].as_str();
        if scope.is_some() && scope != project {
            return None;
        }
        let body = match &row["definition_json"] {
            Value::String(encoded) => serde_json::from_str(encoded).ok()?,
            body => body.clone(),
        };
        if !body.is_object()
            || body.get("steps").is_some_and(|steps| {
                !steps
                    .as_array()
                    .is_some_and(|steps| steps.iter().all(Value::is_object))
            })
        {
            return None;
        }
        Some(Self {
            name: row["name"].as_str()?,
            id: row["id"].as_str()?,
            is_project: scope.is_some(),
            enabled: row["enabled"].as_bool().unwrap_or(true),
            priority: body["priority"].as_i64().unwrap_or_default(),
            tags: row["tags"].as_array().map_or(&[], Vec::as_slice),
            body,
        })
    }

    fn description(&self) -> &str {
        self.body["description"].as_str().unwrap_or_default()
    }

    fn step_count(&self) -> usize {
        self.body["steps"].as_array().map_or(0, Vec::len)
    }
}

fn render_catalog<'a>(
    definitions: impl Iterator<Item = Definition<'a>>,
    tag: Option<&str>,
    as_json: bool,
) -> OperatorOutput {
    let mut rows: Vec<_> = definitions
        .filter(|row| {
            tag.is_none_or(|tag| row.tags.iter().any(|value| value.as_str() == Some(tag)))
        })
        .collect();
    rows.sort_by_key(|row| (!row.is_project, row.priority, row.name));
    if as_json {
        let pipelines: Vec<_> = rows.iter().map(|row| json!({
            "name": row.name, "description": row.description(), "is_project": row.is_project,
            "path": format!("db:/{}", row.id), "step_count": row.step_count(),
        })).collect();
        return json_output(&json!({"count": pipelines.len(), "pipelines": pipelines}));
    }
    if rows.is_empty() {
        return success("No pipelines found.\n".to_owned());
    }
    let mut text = format!("Found {} pipeline(s):\n\n", rows.len());
    for row in rows {
        let marker = if row.is_project { "[project]" } else { "" };
        let _ = writeln!(
            text,
            "  {} ({} steps) {marker}",
            escape_terminal_text(row.name),
            row.step_count()
        );
        if !row.description().is_empty() {
            let description: String = row.description().chars().take(80).collect();
            let _ = writeln!(text, "    {}", escape_terminal_text(&description));
        }
    }
    success(text)
}

async fn submit_run(
    client: &OperatorClient,
    body: &Value,
    deadline: Duration,
    as_json: bool,
) -> OperatorOutput {
    let name = field(body, "name");
    let response = client
        .request_with_deadline(
            Method::POST,
            &["api", "pipelines", "run"],
            &[],
            None,
            Some(body),
            deadline,
        )
        .await;
    let result = match response {
        Ok(reply) => match execution_reply(reply) {
            Ok(result) => result,
            Err(error) => return failure(&format!("Pipeline execution failed in daemon: {error}")),
        },
        Err(error) if error.message == "daemon request timed out" => {
            return success(format!("Pipeline '{name}' is still running in the daemon (HTTP wait timed out). Check progress with: gobby pipelines runs list\n"));
        }
        Err(_) => return unavailable(),
    };
    let status = field(&result, "status");
    let mut output = if as_json {
        json_output(&result)
    } else if status == "waiting_approval" {
        success(format!("⏸ Pipeline '{name}' waiting for approval\n  Execution ID: {}\n  Step: {}\n  Message: {}\n\nTo approve: gobby pipelines approve {}\nTo reject:  gobby pipelines reject {}\n",
            field(&result, "execution_id"), field(&result, "step_id"), field(&result, "message"), field(&result, "token"), field(&result, "token")))
    } else {
        success(format!(
            "Pipeline '{name}' {status}\n  Execution ID: {}\n  Status: {status}\n",
            field(&result, "execution_id")
        ))
    };
    if matches!(status.as_ref(), "failed" | "cancelled" | "interrupted") {
        output.exit = 1;
    }
    output
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn decide(client: &OperatorClient, verb: &str, token: &str, as_json: bool) -> OperatorOutput {
    match client.request(Method::POST, &["api", "pipelines", verb, token], &[], None, None).await {
        Ok(reply) if !matches!(reply.status, StatusCode::OK | StatusCode::ACCEPTED) => {
            failure(&format!("Pipeline {verb} failed in daemon: HTTP {}", reply.status.as_u16()))
        }
        Ok(reply) => match execution_reply(reply) {
            Ok(result) if as_json => json_output(&redact_token(result, token)),
            Ok(result) => success(format!("{} Pipeline {}\n  Execution ID: {}\n  Status: {}\n",
                if verb == "approve" { "✓" } else { "✗" },
                if verb == "approve" { "approved" } else { "rejected" },
                field(&result, "execution_id").replace(token, "[redacted]"),
                field(&result, "status").replace(token, "[redacted]") )),
            Err(error) => failure(&format!("Pipeline {verb} failed in daemon: {}", error.replace(token, "[redacted]"))),
        },
        Err(_) => failure(&format!("Pipeline {verb} outcome unknown. Check progress with: gobby pipelines runs list. If the daemon is stopped, run: gobby start.")),
    }
}

fn execution_reply(reply: OperatorReply) -> Result<Value, String> {
    if !matches!(reply.status, StatusCode::OK | StatusCode::ACCEPTED) && reply.status.is_success() {
        return Err(format!("unexpected HTTP {}", reply.status.as_u16()));
    }
    reply
        .into_json()
        .map_err(|error| error.message)
        .and_then(|value| {
            if value.is_object() {
                Ok(value)
            } else {
                Err("invalid response".to_owned())
            }
        })
}

fn redact_token(value: Value, token: &str) -> Value {
    match value {
        Value::String(value) => Value::String(value.replace(token, "[redacted]")),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| redact_token(value, token))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key.replace(token, "[redacted]"), redact_token(value, token)))
                .collect(),
        ),
        value => value,
    }
}

fn field<'a>(value: &'a Value, key: &str) -> std::borrow::Cow<'a, str> {
    escape_terminal_text(value[key].as_str().unwrap_or_default())
}

fn json_output(value: &Value) -> OperatorOutput {
    OperatorOutput::json(value).unwrap_or_else(OperatorOutput::from_error)
}

fn unavailable() -> OperatorOutput {
    failure("Could not reach the Gobby daemon. Start it with: gobby start")
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{}\n", escape_terminal_text(message)),
        ..Default::default()
    }
}

fn success(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..Default::default()
    }
}
