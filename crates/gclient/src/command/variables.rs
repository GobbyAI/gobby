use std::collections::HashSet;

use gobby_core::session_ref::python_uuid;
use reqwest::Method;
use serde_json::{json, Map, Value};

use super::operator::{
    escape_terminal_text, status_error, CommandError, OperatorClient, OperatorOutput,
};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

enum Action<'a> {
    Get(Option<&'a str>),
    Set { name: &'a str, value: &'a str },
}

struct Options<'a> {
    action: Action<'a>,
    session: Option<&'a str>,
    json: bool,
}

async fn execute(
    options: Options<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let project = client.resolve_project(&context.cwd, None).await?;
    let project = project.as_deref();
    let session = match options
        .session
        .or(context.session.as_deref())
        .filter(|id| !id.is_empty())
    {
        Some(reference) => reference.to_owned(),
        None => latest_session(&client, project).await?,
    };
    match options.action {
        Action::Get(name) => get(&client, &session, project, name, options.json).await,
        Action::Set { name, value } => {
            set(&client, &session, project, name, value, options.json).await
        }
    }
}

async fn latest_session(
    client: &OperatorClient,
    project: Option<&str>,
) -> Result<String, CommandError> {
    let mut cursor: Option<(String, String)> = None;
    let mut seen = HashSet::new();
    loop {
        let mut query = vec![("status", "active"), ("limit", "50")];
        if let Some(project) = project {
            query.push(("project_id", project));
        }
        if let Some((time, id)) = &cursor {
            query.extend([
                ("cursor_updated_at", time.as_str()),
                ("cursor_id", id.as_str()),
            ]);
        }
        let reply = client
            .request(Method::GET, &["api", "sessions"], &query, None, None)
            .await?;
        let page = reply_json(reply)?;
        let rows = page["sessions"].as_array().ok_or_else(invalid_response)?;
        for row in rows {
            if row["source"].as_str().ok_or_else(invalid_response)? != "system" {
                return response_session(&row["id"]);
            }
        }
        let next = &page["next_cursor"];
        if next.is_null() {
            return refused("No active session found. Specify --session.");
        }
        let time = next["updated_at"].as_str().ok_or_else(invalid_response)?;
        let id = response_session(&next["id"])?;
        let next = (time.to_owned(), id);
        if !seen.insert(next.clone()) {
            return refused("Session list cursor did not advance.");
        }
        cursor = Some(next);
    }
}

async fn get(
    client: &OperatorClient,
    session: &str,
    project: Option<&str>,
    name: Option<&str>,
    json_format: bool,
) -> Result<OperatorOutput, CommandError> {
    let name = name.filter(|name| !name.is_empty());
    let direct = name.filter(|name| !name.contains('.'));
    let body = match direct {
        Some(name) => json!({"name": name}),
        None => json!({"brief": false}),
    };
    let answer = request(client, session, project, "get", &body).await?;
    let session = response_session(&answer["session_id"])?;
    if let Some(name) = name {
        let value = if direct.is_some() {
            match answer["exists"].as_bool() {
                Some(true) => Some(answer.get("value").ok_or_else(invalid_response)?),
                Some(false) => None,
                None => return Err(invalid_response()),
            }
        } else {
            variables(&answer)?.get(name)
        };
        if json_format {
            return OperatorOutput::json(&json!({
                "success": true, "session_id": session, "variable": name,
                "value": value, "exists": value.is_some(),
            }));
        }
        let name = escape_terminal_text(name);
        return Ok(printed(match value {
            Some(value) => format!("{name} = {}\n", display_value(value)),
            None => format!("{name}: not set\n"),
        }));
    }
    let values = variables(&answer)?;
    if json_format {
        return OperatorOutput::json(&json!({
            "success": true, "session_id": session, "variables": values,
        }));
    }
    if values.is_empty() {
        return Ok(printed(format!("No variables set for session {session}\n")));
    }
    use std::fmt::Write as _;
    let mut output = format!("Variables for session {session}:\n\n");
    let mut entries: Vec<_> = values.iter().collect();
    entries.sort_unstable_by_key(|(name, _)| name.as_str());
    for (name, value) in entries {
        let _ = writeln!(
            output,
            "  {} = {}",
            escape_terminal_text(name),
            display_value(value)
        );
    }
    Ok(printed(output))
}

async fn set(
    client: &OperatorClient,
    session: &str,
    project: Option<&str>,
    name: &str,
    value: &str,
    json_format: bool,
) -> Result<OperatorOutput, CommandError> {
    let session = match python_uuid(session) {
        Some(id) => id,
        None => {
            let answer = request(client, session, project, "get", &json!({"brief": true})).await?;
            response_session(&answer["session_id"])?
        }
    };
    let value = match value.to_ascii_lowercase().as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "none" | "null" => Value::Null,
        _ => Value::String(value.to_owned()),
    };
    let answer = request(
        client,
        &session,
        project,
        "set",
        &json!({"name": name, "value": value}),
    )
    .await?;
    let value = answer.get("value").ok_or_else(invalid_response)?;
    if json_format {
        let current = request(client, &session, project, "get", &json!({"brief": false})).await?;
        return OperatorOutput::json(&json!({
            "success": true, "session_id": session, "variable": name,
            "value": value, "all_variables": variables(&current)?,
        }));
    }
    Ok(printed(format!(
        "Set {} = {}\n  Session: {session}\n",
        escape_terminal_text(name),
        display_value(value),
    )))
}

async fn request(
    client: &OperatorClient,
    session: &str,
    project: Option<&str>,
    verb: &str,
    body: &Value,
) -> Result<Value, CommandError> {
    let reply = client
        .request(
            Method::POST,
            &["api", "sessions", session, "variables", verb],
            &[],
            project,
            Some(body),
        )
        .await?;
    let answer = reply_json(reply)?;
    match answer["success"].as_bool() {
        Some(true) => Ok(answer),
        Some(false) => refused(
            answer["error"]
                .as_str()
                .unwrap_or("Session variable request refused."),
        ),
        None => Err(invalid_response()),
    }
}

fn reply_json(reply: super::operator::OperatorReply) -> Result<Value, CommandError> {
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    reply.into_json()
}

fn variables(answer: &Value) -> Result<&Map<String, Value>, CommandError> {
    answer["variables"].as_object().ok_or_else(invalid_response)
}

fn response_session(value: &Value) -> Result<String, CommandError> {
    value
        .as_str()
        .and_then(python_uuid)
        .ok_or_else(invalid_response)
}

fn invalid_response() -> CommandError {
    CommandError::connection("Invalid session variable response.")
}

fn refused<T>(message: &str) -> Result<T, CommandError> {
    Err(CommandError {
        code: 1,
        message: format!("Error: {}", escape_terminal_text(message)),
    })
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_repr(text),
        Value::Array(values) => {
            let values: Vec<_> = values.iter().map(display_value).collect();
            format!("[{}]", values.join(", "))
        }
        Value::Object(values) => {
            let entries: Vec<_> = values
                .iter()
                .map(|(name, value)| format!("{}: {}", python_repr(name), display_value(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
