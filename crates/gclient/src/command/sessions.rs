//! Dormant operator entry point for session commands.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use super::operator::{
    escape_terminal_multiline, escape_terminal_text, status_error, OperatorClient, OperatorOutput,
    OperatorReply,
};
use super::option_suggestion::no_such_option;
use super::CommandError;

mod dirty_paths;
mod messages;
mod mutation;
mod restore;
mod summarize;

const LIST_PATH: &[&str] = &["api", "sessions"];
const SHOW_PATH: &[&str] = &["api", "mcp", "gobby-sessions", "tools", "get_session"];
const ATTENTION_PATH: &[&str] = &["api", "attention", "roster"];
const STATUSES: &[&str] = &["active", "completed", "awaiting_handoff", "expired"];
const SOURCES: &[&str] = &["claude", "grok", "codex", "droid", "agy"];
const PAGE_LIMIT: usize = 1000;
/// Python's stats verb counts at most this many of the newest sessions.
const STATS_LIMIT: usize = 10_000;

const GROUP_USAGE: &str = "Usage: gobby sessions [OPTIONS] COMMAND [ARGS]...";
const LIST_USAGE: &str = "Usage: gobby sessions list [OPTIONS]";
const SHOW_USAGE: &str = "Usage: gobby sessions show [OPTIONS] SESSION_ID";
const STATS_USAGE: &str = "Usage: gobby sessions stats [OPTIONS]";
const DELETE_USAGE: &str = "Usage: gobby sessions delete [OPTIONS] SESSION_ID";
const TERMINATE_USAGE: &str = "Usage: gobby sessions terminate-terminal [OPTIONS] REFERENCE";
const DELETE_HELP: &str = "\n\n  Delete a session.\n\nOptions:\n  --yes   Confirm the action without prompting.\n  --help  Show this message and exit.\n";
const TERMINATE_HELP: &str = "\n\n  Terminate a daemon-tracked terminal by terminal or root-session reference.\n\nOptions:\n  --json  Print the daemon response as JSON.\n  --help  Show this message and exit.\n";
const GROUP_HELP: &str = "\n\n  Manage sessions.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  approve-dirty-paths  Let SESSION_REF write exactly PATHS, dirty with no...\n  delete               Delete a session.\n  list                 List sessions with optional filtering.\n  messages             Show messages for a session.\n  restore              Restore session transcript(s) from gzip archives...\n  show                 Show details for a session.\n  stats                Show session statistics.\n  summarize            Create a transcript-based archival summary for a...\n  terminate-terminal   Terminate a daemon-tracked terminal by terminal or...\n";
const LIST_HELP: &str = "\n\n  List sessions with optional filtering.\n\nOptions:\n  -p, --project TEXT              Filter by project (name or UUID)\n  -s, --status [active|completed|awaiting_handoff|expired]\n                                  Filter by status\n  --source [claude|grok|codex|droid|agy]\n                                  Filter by source\n  --machine-id TEXT               Filter by client machine id\n  -n, --limit INTEGER RANGE       Max sessions to show  [x>=1]\n  --json                          Output as JSON\n  --help                          Show this message and exit.\n";
const SHOW_HELP: &str = "\n\n  Show details for a session.\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";
const STATS_HELP: &str = "\n\n  Show session statistics.\n\nOptions:\n  -p, --project TEXT  Filter by project (name or UUID)\n  --help              Show this message and exit.\n";

pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    match arguments
        .split_first()
        .map(|(verb, rest)| (verb.as_str(), rest))
    {
        Some(("approve-dirty-paths", rest)) => return dirty_paths::run(rest, cwd, client).await,
        Some(("messages", rest)) => return messages::run(rest, cwd, client).await,
        Some(("restore", rest)) => return restore::run(rest, cwd, client).await,
        Some(("summarize", rest)) => return summarize::run(rest, cwd, client).await,
        _ => {}
    }
    let command = match parse(arguments) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let output = match command {
        Command::List(options) => list(options, cwd, client).await,
        Command::Show { reference, json } => show(reference, json, cwd, client).await,
        Command::Stats { project } => stats(project, cwd, client).await,
        Command::Delete { reference, yes } => mutation::delete(reference, yes, cwd, client).await,
        Command::Terminate { reference, json } => {
            mutation::terminate(reference, json, client).await
        }
    };
    output.unwrap_or_else(OperatorOutput::from_error)
}

/// The long options Click knows for `sessions list`, for its suggestion.
const LIST_LONG_OPTIONS: &[&str] = &[
    "--help",
    "--json",
    "--limit",
    "--machine-id",
    "--project",
    "--source",
    "--status",
];

enum Command<'a> {
    List(ListOptions<'a>),
    Show { reference: &'a str, json: bool },
    Stats { project: Option<&'a str> },
    Delete { reference: &'a str, yes: bool },
    Terminate { reference: &'a str, json: bool },
}

struct ListOptions<'a> {
    project: Option<&'a str>,
    status: Option<&'a str>,
    source: Option<&'a str>,
    machine: Option<&'a str>,
    limit: usize,
    json: bool,
}

/// The list options whose values click checks after parsing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checked {
    Status = 0,
    Source = 1,
    Limit = 2,
}

fn parse(arguments: &[String]) -> Result<Command<'_>, OperatorOutput> {
    let Some((verb, arguments)) = arguments.split_first() else {
        return Err(usage(GROUP_USAGE, "sessions", "Missing command."));
    };
    let (syntax, command, help, long_options) = match verb.as_str() {
        "list" => (LIST_USAGE, "sessions list", LIST_HELP, LIST_LONG_OPTIONS),
        "show" => (
            SHOW_USAGE,
            "sessions show",
            SHOW_HELP,
            &["--help", "--json"][..],
        ),
        "stats" => (
            STATS_USAGE,
            "sessions stats",
            STATS_HELP,
            &["--help", "--project"][..],
        ),
        "delete" => (
            DELETE_USAGE,
            "sessions delete",
            DELETE_HELP,
            &["--help", "--yes"][..],
        ),
        "terminate-terminal" => (
            TERMINATE_USAGE,
            "sessions terminate-terminal",
            TERMINATE_HELP,
            &["--help", "--json"][..],
        ),
        "--help" => return Err(stdout(format!("{GROUP_USAGE}{GROUP_HELP}"))),
        other => {
            let message = if other.starts_with('-') && other != "-" {
                let (option, value) = option_parts(other);
                if option == "--help" && value.is_some() {
                    return Err(no_value(option));
                }
                no_such_option(option, &["--help"])
            } else {
                format!("No such command '{other}'.")
            };
            return Err(usage(GROUP_USAGE, "sessions", &message));
        }
    };
    let invalid = |message: &str| usage(syntax, command, message);
    let mut options = ListOptions {
        project: None,
        status: None,
        source: None,
        machine: None,
        limit: 20,
        json: false,
    };
    let mut positionals = Vec::new();
    let mut yes = false;
    let (mut show_help, mut order) = (false, Vec::new());
    let mut raw: [Option<&str>; 3] = [None; 3];
    let mut scanning_options = true;
    let mut remaining = arguments.iter().map(String::as_str);
    while let Some(argument) = remaining.next() {
        if scanning_options && argument == "--" {
            scanning_options = false;
            continue;
        }
        if !scanning_options || !argument.starts_with('-') || argument == "-" {
            positionals.push(argument);
            continue;
        }
        let (flag, attached) = option_parts(argument);
        match (flag, attached) {
            // Click answers --help only after every argument parses.
            ("--help", None) => {
                show_help = true;
                continue;
            }
            ("--json", None) if long_options.contains(&flag) => {
                options.json = true;
                continue;
            }
            ("--yes", None) if verb == "delete" => {
                yes = true;
                continue;
            }
            ("--help" | "--json" | "--yes", Some(_)) if long_options.contains(&flag) => {
                return Err(no_value(flag));
            }
            _ => {}
        }
        let accepted = match verb.as_str() {
            "list" => matches!(
                flag,
                "-p" | "--project"
                    | "-s"
                    | "--status"
                    | "--source"
                    | "--machine-id"
                    | "-n"
                    | "--limit"
            ),
            "stats" => matches!(flag, "-p" | "--project"),
            _ => false,
        };
        if !accepted {
            return Err(invalid(&no_such_option(flag, long_options)));
        }
        let value = attached
            .or_else(|| remaining.next())
            .ok_or_else(|| missing_value(flag))?;
        let checked = match flag {
            "-p" | "--project" => {
                options.project = Some(value);
                continue;
            }
            "--machine-id" => {
                options.machine = Some(value);
                continue;
            }
            "-s" | "--status" => Checked::Status,
            "--source" => Checked::Source,
            "-n" | "--limit" => Checked::Limit,
            _ => unreachable!("list option was checked"),
        };
        // Click keeps an option's last value and checks values in first-use order.
        if !order.contains(&checked) {
            order.push(checked);
        }
        raw[checked as usize] = Some(value);
    }
    if show_help {
        return Err(stdout(format!("{syntax}{help}")));
    }
    for checked in order {
        let Some(value) = raw[checked as usize] else {
            continue;
        };
        match checked {
            Checked::Status => {
                options.status =
                    Some(choice(value, STATUSES, "'-s' / '--status'").map_err(|e| invalid(&e))?);
            }
            Checked::Source => {
                options.source =
                    Some(choice(value, SOURCES, "'--source'").map_err(|e| invalid(&e))?);
            }
            Checked::Limit => {
                options.limit = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|limit| *limit > 0)
                    .ok_or_else(|| {
                        let problem = if value.trim().parse::<i128>().is_ok_and(|n| n < 1) {
                            "is not in the range x>=1."
                        } else {
                            "is not a valid integer."
                        };
                        invalid(&format!(
                            "Invalid value for '-n' / '--limit': '{value}' {problem}"
                        ))
                    })?;
            }
        }
    }
    match (verb.as_str(), positionals.as_slice()) {
        ("list", []) => Ok(Command::List(options)),
        ("stats", []) => Ok(Command::Stats {
            project: options.project,
        }),
        ("show", [reference]) => Ok(Command::Show {
            reference,
            json: options.json,
        }),
        ("delete", [reference]) => Ok(Command::Delete { reference, yes }),
        ("terminate-terminal", [reference]) => Ok(Command::Terminate {
            reference,
            json: options.json,
        }),
        ("show" | "delete", []) => Err(invalid("Missing argument 'SESSION_ID'.")),
        ("terminate-terminal", []) => Err(invalid("Missing argument 'REFERENCE'.")),
        ("show" | "delete" | "terminate-terminal", [_, extra @ ..]) | ("list" | "stats", extra) => {
            let label = if extra.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            Err(invalid(&format!(
                "Got unexpected extra {label} ({})",
                extra.join(" ")
            )))
        }
        _ => unreachable!("session command was checked"),
    }
}

/// An option's name and its attached value. Click reads a short cluster's first letter as the
/// option and the rest as its value.
fn option_parts(option: &str) -> (&str, Option<&str>) {
    if option.starts_with("--") {
        return option
            .split_once('=')
            .map_or((option, None), |(flag, value)| (flag, Some(value)));
    }
    match option.char_indices().nth(2) {
        Some((end, _)) => (&option[..end], Some(&option[end..])),
        None => (option, None),
    }
}

fn choice<'a>(value: &'a str, choices: &[&str], flags: &str) -> Result<&'a str, String> {
    if choices.contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "Invalid value for {flags}: '{value}' is not one of '{}'.",
            choices.join("', '")
        ))
    }
}

async fn list(
    options: ListOptions<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let mut project = None;
    if let Some(reference) = options.project {
        match resolve_list_project(reference, cwd, client).await? {
            Some(id) => project = Some(id),
            None => return Ok(project_not_found(reference)),
        }
    }
    let mut filters = Vec::new();
    filters.extend(project.as_deref().map(|project| ("project_id", project)));
    filters.extend(options.status.map(|status| ("status", status)));
    filters.extend(options.source.map(|source| ("source", source)));
    filters.extend(options.machine.map(|machine| ("machine_id", machine)));
    let rows = list_rows(&filters, options.limit, client).await?;
    if options.json {
        let rows: Result<Vec<_>, _> = rows
            .into_iter()
            .map(|row| cli_row(row, "stored_parent_session_id"))
            .collect();
        return OperatorOutput::json(&Value::Array(rows?));
    }
    if rows.is_empty() {
        return Ok(stdout("No sessions found.\n".to_owned()));
    }
    render_list(&rows, client).await.map(stdout)
}

/// Reads up to `limit` of the newest sessions that match `filters`, one page at a time.
async fn list_rows(
    filters: &[(&str, &str)],
    limit: usize,
    client: &OperatorClient,
) -> Result<Vec<Value>, CommandError> {
    let mut rows = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    while rows.len() < limit {
        let count = (limit - rows.len()).min(PAGE_LIMIT);
        let page_limit = count.to_string();
        let mut query = filters.to_vec();
        query.push(("limit", &page_limit));
        if let Some((updated_at, id)) = &cursor {
            query.extend([
                ("cursor_updated_at", updated_at.as_str()),
                ("cursor_id", id.as_str()),
            ]);
        }
        let reply = client
            .request(Method::GET, LIST_PATH, &query, None, None)
            .await?;
        // A server error's body can carry internal detail: report its status alone.
        if reply.status.is_server_error() {
            return Err(CommandError {
                code: 1,
                message: status_error(reply.status),
            });
        }
        let mut response = reply.into_json()?;
        let Some(Value::Array(page)) = response.get_mut("sessions").map(Value::take) else {
            return Err(CommandError::connection("invalid session list response"));
        };
        let empty = page.is_empty();
        rows.extend(page.into_iter().take(count));
        if empty || rows.len() == limit || response["next_cursor"].is_null() {
            break;
        }
        let next = &response["next_cursor"];
        let (Some(updated_at), Some(id)) = (next["updated_at"].as_str(), next["id"].as_str())
        else {
            return Err(CommandError::connection("invalid session list cursor"));
        };
        if cursor
            .as_ref()
            .is_some_and(|(time, current)| time == updated_at && current == id)
        {
            return Err(CommandError::connection(
                "session list cursor did not advance",
            ));
        }
        cursor = Some((updated_at.to_owned(), id.to_owned()));
    }
    Ok(rows)
}

async fn stats(
    project: Option<&str>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    // Python skips the lookup for an empty reference and counts every project.
    let project = match project.filter(|reference| !reference.is_empty()) {
        Some(reference) => match resolve_list_project(reference, cwd, client).await? {
            Some(id) => Some(id),
            None => return Ok(project_not_found(reference)),
        },
        None => None,
    };
    let filters: Vec<_> = project
        .as_deref()
        .map(|project| ("project_id", project))
        .into_iter()
        .collect();
    let rows = list_rows(&filters, STATS_LIMIT, client).await?;
    if rows.is_empty() {
        return Ok(stdout("No sessions found.\n".to_owned()));
    }
    let mut by_status = BTreeMap::<&str, usize>::new();
    let mut by_source = BTreeMap::<&str, usize>::new();
    for row in &rows {
        *by_status.entry(field(row, "status")?).or_default() += 1;
        *by_source.entry(field(row, "source")?).or_default() += 1;
    }
    let mut output = format!("Session Statistics:\n  Total Sessions: {}\n", rows.len());
    for (title, counts) in [("By Status", by_status), ("By Source", by_source)] {
        let _ = write!(output, "\n  {title}:\n");
        for (name, count) in counts {
            let _ = writeln!(output, "    {}: {count}", escape_terminal_text(name));
        }
    }
    Ok(stdout(output))
}

async fn resolve_list_project(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<Option<String>, CommandError> {
    let resolved = match client.resolve_project(cwd, Some(reference)).await {
        Err(error) if error.message.starts_with("unknown project: ") => return Ok(None),
        other => other?,
    };
    // The shared resolver canonicalizes UUIDs without a datastore round trip.
    if let Some(id) = resolved
        .as_deref()
        .filter(|_| Uuid::parse_str(reference).is_ok())
    {
        let response = client
            .request(Method::GET, &["api", "projects", id], &[], None, None)
            .await?;
        if response.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response.into_json()?;
    }
    Ok(resolved)
}

async fn render_list(rows: &[Value], client: &OperatorClient) -> Result<String, CommandError> {
    let mut roster = client
        .request(Method::GET, ATTENTION_PATH, &[], None, None)
        .await?
        .into_json()?;
    let reasons = roster
        .get_mut("blocked_reasons_by_session")
        .ok_or_else(|| CommandError::connection("invalid attention roster response"))?;
    let attention: BTreeMap<String, Vec<String>> = serde_json::from_value(reasons.take())
        .map_err(|_| CommandError::connection("invalid attention roster response"))?;
    let mut output = format!("Found {} sessions:\n\n", rows.len());
    for row in rows {
        let id = field(row, "id")?;
        let source = escape_terminal_text(field(row, "source")?);
        let reference = escape_terminal_text(field(row, "ref")?);
        let icon = match row["status"].as_str() {
            Some("active") => "●",
            Some("completed") => "✓",
            Some("awaiting_handoff") => "→",
            Some("expired") => "○",
            _ => "?",
        };
        let blocked = attention.get(id).map_or_else(String::new, |reasons| {
            let reason = reasons
                .iter()
                .map(|reason| escape_terminal_text(reason))
                .collect::<Vec<_>>()
                .join("; ");
            if reasons.len() == 1 {
                format!("! {reason}")
            } else {
                format!("!{} {reason}", reasons.len())
            }
        });
        let total = i128::from(tokens(row, "usage_input_tokens"))
            + i128::from(tokens(row, "usage_output_tokens"));
        let total = match total {
            1_000_000.. => format!("{:.1}M", total as f64 / 1_000_000.0),
            1_000.. => format!("{:.1}K", total as f64 / 1_000.0),
            1.. => total.to_string(),
            _ => String::new(),
        };
        let short_id: String = id.chars().take(8).collect();
        let short_id = escape_terminal_text(&short_id);
        let _ = writeln!(
            output,
            "{icon} {reference:<5} {short_id}  {source:<12} {blocked:<28} {total}"
        );
    }
    Ok(output)
}

pub(super) async fn lookup(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorReply, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    lookup_reply(reference, project.as_deref(), client).await
}

async fn lookup_reply(
    reference: &str,
    project: Option<&str>,
    client: &OperatorClient,
) -> Result<OperatorReply, CommandError> {
    let request = json!({"session_id": reference});
    client
        .request(Method::POST, SHOW_PATH, &[], project, Some(&request))
        .await
}

async fn show(
    reference: &str,
    json_format: bool,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    match lookup_row(reference, project.as_deref(), client).await? {
        None => Ok(OperatorOutput {
            exit: 1,
            ..OperatorOutput::default()
        }),
        Some(row) if json_format => OperatorOutput::json(&cli_row(row, "parent_session_id")?),
        Some(row) => render_show(&row).map(stdout),
    }
}

async fn lookup_row(
    reference: &str,
    project: Option<&str>,
    client: &OperatorClient,
) -> Result<Option<Value>, CommandError> {
    let mut response = lookup_reply(reference, project, client)
        .await?
        .into_json()?;
    if response["success"] != true {
        return Err(CommandError {
            code: 1,
            message: "Daemon could not look up the session".to_owned(),
        });
    }
    let row = response["result"].take();
    match row["found"].as_bool() {
        Some(false) => Ok(None),
        Some(true) => Ok(Some(row)),
        None => Err(CommandError::connection("invalid session lookup response")),
    }
}

fn render_show(row: &Value) -> Result<String, CommandError> {
    let text = |name| field(row, name).map(escape_terminal_text);
    let id = text("id")?;
    let source = text("source")?;
    let project = text("project_id")?;
    let status = escape_terminal_text(row["status"].as_str().unwrap_or("None"));
    let mut output =
        format!("Session: {id}\nStatus: {status}\nSource: {source}\nProject: {project}\n");
    if let Some(branch) = nonempty(row, "git_branch").map(escape_terminal_text) {
        let _ = writeln!(output, "Branch: {branch}");
    }
    let _ = writeln!(
        output,
        "Created: {}\nUpdated: {}",
        text("created_at")?,
        text("updated_at")?
    );
    if let Some(parent) = nonempty(row, "parent_session_id").map(escape_terminal_text) {
        let _ = writeln!(output, "Parent: {parent}");
    }
    let input = tokens(row, "usage_input_tokens");
    let output_tokens = tokens(row, "usage_output_tokens");
    if input > 0 || output_tokens > 0 {
        let _ = writeln!(
            output,
            "\nUsage Stats:\n  Input Tokens: {input}\n  Output Tokens: {output_tokens}\n  Cache Write: {}\n  Cache Read: {}",
            tokens(row, "usage_cache_creation_tokens"),
            tokens(row, "usage_cache_read_tokens"),
        );
    }
    if let Some(summary) = nonempty(row, "summary_markdown") {
        let cutoff = summary.char_indices().nth(500).map(|(index, _)| index);
        let _ = writeln!(
            output,
            "\nSummary:\n{}",
            escape_terminal_multiline(&summary[..cutoff.unwrap_or(summary.len())])
        );
        if cutoff.is_some() {
            output.push_str("...\n");
        }
    }
    Ok(output)
}

// The CLI's JSON contract fixes field order and excludes HTTP or MCP metadata.
const CLI_FIELDS: &[&str] = &[
    "ref",
    "external_id",
    "machine_id",
    "source",
    "project_id",
    "reasoning_effort",
    "status",
    "transcript_path",
    "summary_path",
    "summary_markdown",
    "handoff_markdown",
    "summary_source_context_hash",
    "summary_generation_mode",
    "summary_generated_at",
    "git_branch",
    "parent_session_id",
    "agent_depth",
    "spawned_by_agent_id",
    "workflow_name",
    "agent_run_id",
    "context_injected",
    "original_prompt",
    "usage_input_tokens",
    "usage_output_tokens",
    "usage_cache_creation_tokens",
    "usage_cache_read_tokens",
    "context_window",
    "context_used_tokens",
    "context_usage_ratio",
    "context_usage_source",
    "context_usage_confidence",
    "context_usage_updated_at",
    "last_prompt_input_tokens",
    "last_prompt_uncached_input_tokens",
    "last_prompt_cache_read_tokens",
    "last_prompt_cache_creation_tokens",
    "last_completion_output_tokens",
    "model",
    "is_local",
    "terminal_context",
    "had_edits",
    "chat_mode",
    "message_count",
    "turn_count",
    "tool_call_count",
    "last_assistant_content",
    "approved_tools_json",
    "session_type",
    "sandbox_enabled",
    "sandbox_policy_hash",
    "workspace_path",
    "workspace_generation",
    "startup_claim_generation",
    "startup_claim_owner",
    "startup_claim_state",
    "can_proxy_attach",
    "created_at",
    "updated_at",
    "last_activity",
    "seq_num",
    "claimed_task_refs",
    "created_task_refs",
    "closed_task_refs",
    "id",
];

fn cli_row(row: Value, parent_field: &str) -> Result<Value, CommandError> {
    let Value::Object(mut fields) = row else {
        return Err(CommandError::connection("invalid session row"));
    };
    CLI_FIELDS
        .iter()
        .map(|&key| {
            let source = if key == "parent_session_id" {
                parent_field
            } else {
                key
            };
            fields
                .swap_remove(source)
                .map(|value| (key.to_owned(), value))
                .ok_or_else(|| {
                    CommandError::connection(format!("session response is missing {source}"))
                })
        })
        .collect::<Result<serde_json::Map<_, _>, _>>()
        .map(Value::Object)
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str, CommandError> {
    row[name]
        .as_str()
        .ok_or_else(|| CommandError::connection(format!("invalid session {name}")))
}

fn nonempty<'a>(row: &'a Value, name: &str) -> Option<&'a str> {
    row[name].as_str().filter(|value| !value.is_empty())
}

fn tokens(row: &Value, name: &str) -> i64 {
    row[name].as_i64().unwrap_or(0)
}

fn usage(syntax: &str, command: &str, problem: &str) -> OperatorOutput {
    // The problem quotes caller arguments, so it is escaped before it reaches the terminal.
    let problem = escape_terminal_text(problem);
    OperatorOutput {
        exit: 2,
        stderr: format!("{syntax}\nTry 'gobby {command} --help' for help.\n\nError: {problem}\n"),
        ..OperatorOutput::default()
    }
}

/// Click reports an option missing its value with the error line alone, without usage.
fn missing_value(flag: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Error: Option '{}' requires an argument.\n",
            escape_terminal_text(flag)
        ),
        ..OperatorOutput::default()
    }
}

/// Click reports a flag given a value with the error line alone, without usage.
fn no_value(flag: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Error: Option '{}' does not take a value.\n",
            escape_terminal_text(flag)
        ),
        ..OperatorOutput::default()
    }
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn project_not_found(reference: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Project not found: {}\n", escape_terminal_text(reference)),
        ..OperatorOutput::default()
    }
}
