use std::{fmt::Write as _, path::Path, time::Duration};

use gobby_core::json::{dumps, Json, PYTHON};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    click::{Click, ValueOption},
    operator::{escape_terminal_text, OperatorClient, OperatorOutput},
    operator_dispatch::{not_ported, OperatorContext},
    CommandError,
};

const ROSTER: &[&str] = &["api", "source-control", "worktrees", "operator"];
const STATUSES: &[&str] = &["active", "stale", "merged", "abandoned"];
const ROW: &[&str] = &[
    "id",
    "project_id",
    "machine_id",
    "task_id",
    "branch_name",
    "worktree_path",
    "base_branch",
    "agent_session_id",
    "status",
    "created_at",
    "updated_at",
    "last_activity_at",
    "merged_at",
    "merge_state",
    "cleanup_after",
    "workspace_role",
];

const GROUP: Click<'static> = Click {
    command: "worktrees",
    usage: "Usage: gobby worktrees [OPTIONS] COMMAND [ARGS]...\n",
};
const LIST: Click<'static> = Click {
    command: "worktrees list",
    usage: "Usage: gobby worktrees list [OPTIONS]\n",
};
const SHOW: Click<'static> = Click {
    command: "worktrees show",
    usage: "Usage: gobby worktrees show [OPTIONS] WORKTREE_REF\n",
};
const STALE: Click<'static> = Click {
    command: "worktrees stale",
    usage: "Usage: gobby worktrees stale [OPTIONS]\n",
};
const STATS: Click<'static> = Click {
    command: "worktrees stats",
    usage: "Usage: gobby worktrees stats [OPTIONS]\n",
};
const GROUP_HELP: &str = "\n  Manage git worktrees for parallel development.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  claim    Claim a worktree for a session (UUID or prefix).\n  cleanup  Clean up stale worktrees.\n  create   Create a new worktree for parallel development.\n  delete   Delete a worktree (UUID or prefix).\n  list     List worktrees.\n  release  Release a worktree (UUID or prefix).\n  show     Show details for a worktree (UUID or prefix).\n  stale    Detect stale worktrees.\n  stats    Show worktree statistics.\n  sync     Sync worktree with its base branch (UUID or prefix).\n";
const LIST_HELP: &str = "\n  List worktrees.\n\nOptions:\n  -s, --status [active|stale|merged|abandoned]\n                                  Filter by status\n  -p, --project TEXT              Filter by project (name or UUID)\n  --json                          Output as JSON\n  --help                          Show this message and exit.\n";
const SHOW_HELP: &str = "\n  Show details for a worktree (UUID or prefix).\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";
const STALE_HELP: &str = "\n  Detect stale worktrees.\n\nOptions:\n  -d, --days INTEGER  Days of inactivity to consider stale\n  --json              Output as JSON\n  --help              Show this message and exit.\n";
const STATS_HELP: &str = "\n  Show worktree statistics.\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";
const LIST_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--status",
        short: Some("-s"),
    },
    ValueOption {
        long: "--project",
        short: Some("-p"),
    },
];
const DAYS_OPTION: &[ValueOption] = &[ValueOption {
    long: "--days",
    short: Some("-d"),
}];

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (leaf, arguments) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let (click, help, options, positions) = match leaf {
        "list" => (LIST, LIST_HELP, LIST_OPTIONS, &[][..]),
        "show" => (SHOW, SHOW_HELP, &[][..], &["WORKTREE_REF"][..]),
        "stale" => (STALE, STALE_HELP, DAYS_OPTION, &[][..]),
        "stats" => (STATS, STATS_HELP, &[][..], &[][..]),
        "claim" | "cleanup" | "create" | "delete" | "release" | "sync" => {
            return not_ported(&format!("worktrees {leaf}"));
        }
        _ => return GROUP.unknown_command(leaf),
    };
    let parsed = match click.parse(arguments, &["--json"], options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return click.help(help);
    }
    if let Err(output) = click.exact_positions(&parsed.positions, positions) {
        return output;
    }
    let status = parsed.value("--status");
    if let Some(status) = status.filter(|status| !STATUSES.contains(status)) {
        let status = escape_terminal_text(status);
        return click.usage_error(&format!(
            "Invalid value for '-s' / '--status': '{status}' is not one of '{}'.",
            STATUSES.join("', '")
        ));
    }
    let days = parsed.value("--days").unwrap_or("7");
    let Ok(days) = days.trim().parse::<i64>() else {
        return click.usage_error(&format!(
            "Invalid value for '-d' / '--days': '{}' is not a valid integer.",
            escape_terminal_text(days)
        ));
    };
    let client = match context.daemon_url().and_then(|url| {
        OperatorClient::for_local_listener(&url, &context.gobby_home, &context.bootstrap_path())
    }) {
        Ok(client) => client,
        Err(error) => return OperatorOutput::from_error(error),
    };
    let json = parsed.has("--json");
    let result = match leaf {
        "list" => {
            list(
                &client,
                &context.cwd,
                parsed.value("--project"),
                status,
                json,
            )
            .await
        }
        "show" => show(&client, parsed.positions[0], json).await,
        "stale" => stale(&client, days, json).await,
        _ => stats(&client, &context.cwd, json).await,
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn list(
    client: &OperatorClient,
    cwd: &Path,
    project: Option<&str>,
    status: Option<&str>,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let project = match project.filter(|project| !project.is_empty()) {
        Some(project) => client.resolve_project(cwd, Some(project)).await?,
        None => None,
    };
    let query: Vec<_> = [("project_id", project.as_deref()), ("status", status)]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect();
    let rows = roster(client, &query).await?;
    if json {
        return OperatorOutput::json(&Value::Array(rows));
    }
    if rows.is_empty() {
        return Ok(stdout("No worktrees found.\n".into()));
    }
    let mut output = format!("Found {} worktree(s):\n\n", rows.len());
    for row in &rows {
        let status = nullable_field(row, "status")?;
        let icon = match status {
            "active" => "●",
            "stale" => "○",
            "merged" => "✓",
            "abandoned" => "✗",
            _ => "?",
        };
        let id = escape_terminal_text(field(row, "id")?);
        let branch = escape_terminal_text(nullable_field(row, "branch_name")?);
        let status = escape_terminal_text(status);
        let _ = write!(output, "{icon} {id}  {branch:<30} {status:<10}");
        if let Some(session) = row["agent_session_id"].as_str().filter(|id| !id.is_empty()) {
            let short: String = session.chars().take(8).collect();
            let _ = write!(output, " (session: {})", escape_terminal_text(&short));
        }
        output.push('\n');
    }
    Ok(stdout(output))
}

async fn roster(
    client: &OperatorClient,
    query: &[(&str, &str)],
) -> Result<Vec<Value>, CommandError> {
    let response = client
        .request(Method::GET, ROSTER, query, None, None)
        .await?
        .into_json()?;
    let rows = response["worktrees"]
        .as_array()
        .ok_or_else(invalid_response)?;
    rows.iter().take(50).map(project_row).collect()
}

async fn show(
    client: &OperatorClient,
    reference: &str,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let not_found = || click_error(&format!("Worktree not found: {reference}"));
    let row = if reference.len() == 36 && Uuid::parse_str(reference).is_ok() {
        let mut response = client
            .request(
                Method::GET,
                ROSTER,
                &[("worktree_id", reference)],
                None,
                None,
            )
            .await?
            .into_json()?;
        if response["error_code"] == "machine_ownership_mismatch" {
            let object = response.as_object_mut().ok_or_else(invalid_response)?;
            object.sort_keys();
            let message = dumps(&Json::from(&response), PYTHON).map_err(|_| invalid_response())?;
            return Err(click_error(&message));
        }
        match response.get("worktree") {
            Some(Value::Null) => return Err(not_found()),
            Some(row) => project_row(row)?,
            None => return Err(invalid_response()),
        }
    } else {
        let rows = roster(client, &[]).await?;
        let matches: Vec<_> = rows
            .iter()
            .filter(|row| {
                row["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(reference))
            })
            .collect();
        match matches.as_slice() {
            [] => return Err(not_found()),
            [row] => (*row).clone(),
            _ => {
                let shown = escape_terminal_text(reference);
                let mut stderr = format!("Ambiguous worktree reference '{shown}' matches:\n");
                for row in matches {
                    let short: String = field(row, "id")?.chars().take(8).collect();
                    let branch = escape_terminal_text(nullable_field(row, "branch_name")?);
                    let _ = writeln!(stderr, "  {} ({branch})", escape_terminal_text(&short));
                }
                let _ = writeln!(stderr, "Error: Ambiguous worktree reference: {shown}");
                return Ok(OperatorOutput {
                    exit: 1,
                    stderr,
                    ..OperatorOutput::default()
                });
            }
        }
    };
    if json {
        return OperatorOutput::json(&row);
    }
    let mut output = format!("Worktree: {}\n", escape_terminal_text(field(&row, "id")?));
    for (label, key) in [
        ("Status", "status"),
        ("Branch", "branch_name"),
        ("Path", "worktree_path"),
        ("Base Branch", "base_branch"),
    ] {
        let value = escape_terminal_text(nullable_field(&row, key)?);
        let _ = writeln!(output, "  {label}: {value}");
    }
    for (label, key) in [("Project", "project_id"), ("Session", "agent_session_id")] {
        if let Some(value) = row[key].as_str().filter(|value| !value.is_empty()) {
            let _ = writeln!(output, "  {label}: {}", escape_terminal_text(value));
        }
    }
    for (label, key) in [("Created", "created_at"), ("Updated", "updated_at")] {
        let _ = writeln!(
            output,
            "  {label}: {}",
            escape_terminal_text(field(&row, key)?)
        );
    }
    Ok(stdout(output))
}

fn project_row(row: &Value) -> Result<Value, CommandError> {
    field(row, "id")?;
    Ok(Value::Object(
        ROW.iter()
            .map(|&key| (key.into(), row[key].clone()))
            .collect(),
    ))
}

async fn stale(
    client: &OperatorClient,
    days: i64,
    emit_json: bool,
) -> Result<OperatorOutput, CommandError> {
    let hours = days
        .checked_mul(24)
        .ok_or_else(|| click_error("Days of inactivity is too large"))?;
    let result = tool(
        client,
        "detect_stale_worktrees",
        json!({"hours": hours}),
        30,
    )
    .await?;
    if emit_json {
        return OperatorOutput::json(&result);
    }
    let empty = Vec::new();
    let rows = match result.get("stale_worktrees") {
        Some(value) => value.as_array().ok_or_else(invalid_response)?,
        None => &empty,
    };
    if rows.is_empty() {
        return Ok(stdout(format!(
            "No stale worktrees found (inactive > {days} days)\n"
        )));
    }
    let mut output = format!(
        "Found {} stale worktree(s) (inactive > {days} days):\n\n",
        rows.len()
    );
    for row in rows {
        let id = escape_terminal_text(field(row, "id")?);
        let branch = escape_terminal_text(field(row, "branch_name")?);
        let updated = escape_terminal_text(row["updated_at"].as_str().unwrap_or("unknown"));
        let _ = writeln!(output, "  {id}: {branch} (last updated: {updated})");
    }
    Ok(stdout(output))
}

async fn stats(
    client: &OperatorClient,
    cwd: &Path,
    emit_json: bool,
) -> Result<OperatorOutput, CommandError> {
    let result = tool(
        client,
        "get_worktree_stats",
        json!({"project_path": cwd}),
        10,
    )
    .await?;
    if emit_json {
        return OperatorOutput::json(&result);
    }
    let total = result["total"].as_i64().unwrap_or(0);
    let mut output = format!("Worktree Statistics:\n  Total: {total}\n");
    for (label, key) in [
        ("Active", "active"),
        ("Stale", "stale"),
        ("Merged", "merged"),
        ("Abandoned", "abandoned"),
        ("With Sessions", "with_sessions"),
    ] {
        let count = result["counts"][key].as_i64().unwrap_or(0);
        let _ = writeln!(output, "  {label}: {count}");
    }
    Ok(stdout(output))
}

async fn tool(
    client: &OperatorClient,
    name: &str,
    body: Value,
    timeout: u64,
) -> Result<Value, CommandError> {
    let mut response = client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "gobby-worktrees", "tools", name],
            &[],
            None,
            Some(&body),
            Duration::from_secs(timeout),
        )
        .await?
        .into_json()?;
    if !response.is_object() {
        return Err(click_error(&format!(
            "Invalid response from Gobby daemon for {name}: expected a JSON object"
        )));
    }
    match response["success"].as_bool() {
        Some(true) => match response.get_mut("result").filter(|value| value.is_object()) {
            Some(result) => Ok(result.take()),
            None => Ok(response),
        },
        Some(false) => {
            let reason = response["error"]
                .as_str()
                .filter(|reason| !reason.is_empty())
                .unwrap_or("No failure reason was provided");
            let mut diagnostic = format!("Failed to {}: {reason}", name.replace('_', " "));
            if let Some(message) = response["message"]
                .as_str()
                .filter(|message| !message.is_empty() && *message != reason)
            {
                let _ = write!(diagnostic, ": {message}");
            }
            Err(click_error(&diagnostic))
        }
        None => Err(click_error(&format!(
            "Invalid response from Gobby daemon for {name}: missing boolean 'success'"
        ))),
    }
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str, CommandError> {
    row[name].as_str().ok_or_else(invalid_response)
}

fn nullable_field<'a>(row: &'a Value, name: &str) -> Result<&'a str, CommandError> {
    match &row[name] {
        Value::Null => Ok("None"),
        Value::String(value) => Ok(value),
        _ => Err(invalid_response()),
    }
}

fn invalid_response() -> CommandError {
    CommandError::connection("Invalid worktree response from Gobby daemon")
}

fn click_error(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {}", escape_terminal_text(message)),
    }
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
