use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::super::operator::escape_terminal_multiline;
use super::{
    cwd_project, failure, items, printed, reply_body, shown, status_error, Arguments, CommandError,
    Console, OperatorClient, OperatorOutput, OUTSIDE_PROJECT,
};

const REGISTRY_DEADLINE: Duration = Duration::from_secs(30);

pub(super) fn confirm_removal(
    open_console: impl FnOnce() -> io::Result<Console>,
) -> Result<(), OperatorOutput> {
    let mut console = open_console().map_err(|error| failure(refused(error.to_string())))?;
    match console.confirm("Are you sure you want to remove this server?") {
        Ok(true) => Ok(()),
        Ok(false) => Err(OperatorOutput {
            exit: 1,
            stderr: "Aborted!\n".into(),
            ..OperatorOutput::default()
        }),
        Err(stop) => Err(stop.into()),
    }
}

pub(super) async fn import(
    cwd: &Path,
    client: &OperatorClient,
    call: &Arguments<'_>,
) -> Result<OperatorOutput, CommandError> {
    check_health(client).await?;
    let from_project = call.value("--from-project");
    let github_url = call.value("--github");
    let query = call.value("--query");
    if [from_project, github_url, query]
        .into_iter()
        .flatten()
        .all(str::is_empty)
    {
        return Err(refused(
            "Specify at least one source: --from-project, --github, or --query",
        ));
    }
    let project = write_project(cwd, client, call.has("--global")).await?;
    let scope = if project.is_some() {
        "project"
    } else {
        "global"
    };
    let servers: Vec<_> = call.values("--server").collect();
    let payload = json!({
        "from_project": from_project,
        "github_url": github_url,
        "query": query,
        "servers": (!servers.is_empty()).then_some(servers),
        "project_id": project,
        "scope": scope,
    });
    let reply = client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "servers", "import"],
            &[],
            None,
            Some(&payload),
            REGISTRY_DEADLINE,
        )
        .await?;
    let body = reply_body(reply)?;
    if call.has("--json") {
        return OperatorOutput::json(&body);
    }
    Ok(import_output(&body))
}

pub(super) async fn remove(
    cwd: &Path,
    client: &OperatorClient,
    global: bool,
    name: &str,
) -> Result<OperatorOutput, CommandError> {
    check_health(client).await?;
    let project = write_project(cwd, client, global).await?;
    let query = match project.as_deref() {
        Some(id) => &[("scope", "project"), ("project_id", id)][..],
        None => &[("scope", "global")][..],
    };
    let reply = client
        .request_with_deadline(
            Method::DELETE,
            &["api", "mcp", "servers", name],
            query,
            None,
            None,
            REGISTRY_DEADLINE,
        )
        .await?;
    let body = reply_body(reply)?;
    if body.get("success").and_then(Value::as_bool) == Some(true) {
        let name = super::escape_terminal_text(name);
        Ok(printed(format!("Removed MCP server: {name}\n")))
    } else {
        Err(refused(shown(body.get("error"), "Failed to remove server")))
    }
}

async fn check_health(client: &OperatorClient) -> Result<(), CommandError> {
    let reply = client
        .request(Method::GET, &["api", "health"], &[], None, None)
        .await?;
    if reply.status != StatusCode::OK {
        return Err(refused(status_error(reply.status)));
    }
    Ok(())
}

async fn write_project(
    cwd: &Path,
    client: &OperatorClient,
    global: bool,
) -> Result<Option<String>, CommandError> {
    if global {
        return Ok(None);
    }
    cwd_project(cwd, client)
        .await?
        .map(Some)
        .ok_or_else(|| refused(OUTSIDE_PROJECT))
}

fn import_output(body: &Value) -> OperatorOutput {
    match body.get("status").and_then(Value::as_str) {
        Some("needs_configuration") => return configuration_output(body, true),
        Some("requires_approval") => return configuration_output(body, false),
        _ => {}
    }
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        let mut output = failure(refused(shown(body.get("error"), "Import failed")));
        let projects = items(body.get("available_projects"));
        if !projects.is_empty() {
            output.stdout = format!("Available projects: {}\n", shown_list(projects));
        }
        return output;
    }

    let mut stdout = String::new();
    for (field, heading, suffix, marker) in [
        ("imported", "Imported", "", '+'),
        ("skipped", "Skipped", " existing", '-'),
    ] {
        let entries = items(body.get(field));
        if !entries.is_empty() {
            let _ = writeln!(stdout, "{heading} {}{suffix} server(s):", entries.len());
            for entry in entries {
                let _ = writeln!(stdout, "  {marker} {}", shown(Some(entry), "None"));
            }
        }
    }
    let failed = items(body.get("failed"));
    if !failed.is_empty() {
        let _ = writeln!(stdout, "Failed to import {} server(s):", failed.len());
        for item in failed {
            let name = shown(item.get("name"), "None");
            let error = shown(item.get("error"), "None");
            let _ = writeln!(stdout, "  x {name}: {error}");
        }
    }
    printed(stdout)
}

fn configuration_output(body: &Value, needs_secrets: bool) -> OperatorOutput {
    let mut stdout = if needs_secrets {
        "Server configuration extracted but needs secrets:\n".to_owned()
    } else {
        "Server configuration extracted and ready for approval:\n".to_owned()
    };
    let config = &body["config"];
    let name = shown(config.get("name"), "None");
    let transport = shown(config.get("transport"), "None");
    let _ = writeln!(stdout, "  Name: {name}\n  Transport: {transport}");
    let missing = items(body.get("missing"));
    if needs_secrets && !missing.is_empty() {
        let _ = writeln!(stdout, "  Missing secrets: {}", shown_list(missing));
    }
    if let Some(instructions) = body["instructions"]
        .as_str()
        .filter(|line| !line.is_empty())
    {
        let _ = writeln!(
            stdout,
            "\nInstructions:\n{}",
            escape_terminal_multiline(instructions)
        );
    }
    let action = if needs_secrets {
        "add with required values"
    } else {
        "add this server"
    };
    let _ = writeln!(stdout, "\nUse 'gobby mcp-proxy add-server' to {action}.");
    printed(stdout)
}

fn shown_list(values: &[Value]) -> String {
    values
        .iter()
        .map(|item| shown(Some(item), "None"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn refused(message: impl Into<String>) -> CommandError {
    CommandError {
        code: 1,
        message: message.into(),
    }
}
