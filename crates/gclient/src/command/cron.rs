//! Dormant operator cron commands (`src/gobby/cli/cron.py`).

use std::path::Path;

use chrono::{DateTime, Local, SecondsFormat};
use reqwest::Method;
use serde_json::Value;

use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::option_suggestion::no_such_option;
use super::CommandError;

mod verbs;

#[cfg(test)]
#[path = "../../tests/cron_verb.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/cron_operator_verb.rs"]
mod operator_tests;

const HELP: &str = "Usage: gobby cron [OPTIONS] COMMAND [ARGS]...

  Manage cron jobs.

Options:
  --help  Show this message and exit.

Commands:
  add     Add a new cron job.
  edit    Edit a cron job's configuration.
  list    List cron jobs.
  park    Pause scheduling for a system-managed cron job.
  remove  Remove a cron job.
  run     Trigger immediate execution of a cron job.
  runs    Show run history for a cron job.
  toggle  Toggle a cron job enabled/disabled.
  wake    Resume scheduling for a parked system-managed cron job.
";
const LIST_HELP: &str = "Usage: gobby cron list [OPTIONS]

  List cron jobs.

Options:
  -p, --project TEXT      Filter by project (name or UUID)
  --enabled / --disabled  Filter by enabled state
  --json                  Output as JSON
  --help                  Show this message and exit.
";
/// The long options Click knows for the group and for `list`, for its suggestion.
const GROUP_LONG_OPTIONS: &[&str] = &["--help"];
const LIST_LONG_OPTIONS: &[&str] = &["--disabled", "--enabled", "--help", "--json", "--project"];
/// The fields `--json` prints, in Python's order.
const FIELDS: &[&str] = &[
    "id",
    "project_id",
    "name",
    "display_name",
    "description",
    "schedule_type",
    "cron_expr",
    "interval_seconds",
    "run_at",
    "timezone",
    "action_type",
    "action_config",
    "enabled",
    "is_system",
    "next_run_at",
    "last_run_at",
    "last_status",
    "consecutive_failures",
    "created_at",
    "updated_at",
];
const PAGE_SIZE: &str = "50";

#[derive(Default)]
struct ListOptions {
    project: Option<String>,
    enabled: Option<bool>,
    json: bool,
}

pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let Some((verb, arguments)) = arguments.split_first() else {
        return refused(HELP.into());
    };
    match verb.as_str() {
        "--help" => printed(HELP.into()),
        "list" => match parse_list(arguments) {
            Ok(options) => list(&options, cwd, client)
                .await
                .unwrap_or_else(OperatorOutput::from_error),
            Err(output) => output,
        },
        "add" | "edit" | "park" | "remove" | "run" | "runs" | "toggle" | "wake" => {
            verbs::run(verb, arguments, cwd, client).await
        }
        option if option.starts_with('-') && option != "-" => match split_option(option) {
            ("--help", Some(_)) => {
                refused("Error: Option '--help' does not take a value.\n".into())
            }
            (option, _) => misused(HELP, &no_such_option(option, GROUP_LONG_OPTIONS)),
        },
        other => misused(HELP, &format!("No such command '{other}'.")),
    }
}

/// Reads the `list` options, or returns the help or usage error to print instead.
fn parse_list(arguments: &[String]) -> Result<ListOptions, OperatorOutput> {
    let mut options = ListOptions::default();
    let mut extra: Vec<&str> = Vec::new();
    let mut help = false;
    let mut rest = arguments.iter();
    while let Some(word) = rest.next() {
        if word == "--" {
            extra.extend(rest.by_ref().map(String::as_str));
            break;
        }
        if word == "-" || !word.starts_with('-') {
            extra.push(word);
            continue;
        }
        let (option, attached) = split_option(word);
        if matches!(option, "-p" | "--project") {
            let value = attached.or_else(|| rest.next().map(String::as_str));
            let Some(value) = value else {
                return Err(refused(format!(
                    "Error: Option '{option}' requires an argument.\n"
                )));
            };
            options.project = Some(value.to_owned());
            continue;
        }
        match option {
            "--help" => help = true,
            "--json" => options.json = true,
            "--enabled" => options.enabled = Some(true),
            "--disabled" => options.enabled = Some(false),
            _ => {
                return Err(misused(
                    LIST_HELP,
                    &no_such_option(option, LIST_LONG_OPTIONS),
                ))
            }
        }
        if attached.is_some() {
            return Err(refused(format!(
                "Error: Option '{option}' does not take a value.\n"
            )));
        }
    }
    if help {
        return Err(printed(LIST_HELP.into()));
    }
    if !extra.is_empty() {
        let plural = if extra.len() == 1 { "" } else { "s" };
        let message = format!(
            "Got unexpected extra argument{plural} ({})",
            extra.join(" ")
        );
        return Err(misused(LIST_HELP, &message));
    }
    Ok(options)
}

/// Splits `--option=value` and `-ovalue`.
fn split_option(word: &str) -> (&str, Option<&str>) {
    if word.starts_with("--") {
        return word
            .split_once('=')
            .map_or((word, None), |(option, value)| (option, Some(value)));
    }
    match word.char_indices().nth(2) {
        Some((end, _)) => (&word[..end], Some(&word[end..])),
        None => (word, None),
    }
}

async fn list(
    options: &ListOptions,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    // Python reads an empty reference as no filter.
    let project = match options.project.as_deref().filter(|text| !text.is_empty()) {
        Some(reference) => client
            .resolve_project(cwd, Some(reference))
            .await
            .map_err(|error| project_error(error, reference))?,
        None => None,
    };
    let jobs = read_jobs(project.as_deref(), options.enabled, client).await?;
    if options.json {
        return OperatorOutput::json(&jobs.iter().map(known_fields).collect());
    }
    if jobs.is_empty() {
        return Ok(printed("No cron jobs found.\n".into()));
    }
    let mut stdout = format!("Found {} cron job(s):\n\n", jobs.len());
    for job in &jobs {
        stdout.push_str(&line(job)?);
    }
    Ok(printed(stdout))
}

/// Python's message for an unknown project. Every other resolver error keeps its own, escaped.
fn project_error(error: CommandError, reference: &str) -> CommandError {
    // The resolver escapes the reference in its message.
    if error.message == format!("unknown project: {}", escape_terminal_text(reference)) {
        return CommandError {
            code: 1,
            message: format!("Project not found: {}", escape_terminal_text(reference)),
        };
    }
    CommandError {
        message: escape_terminal_text(&error.message).into_owned(),
        ..error
    }
}

/// Reads every page, so that a listing is either complete or an error.
async fn read_jobs(
    project: Option<&str>,
    enabled: Option<bool>,
    client: &OperatorClient,
) -> Result<Vec<Value>, CommandError> {
    let mut jobs = Vec::new();
    let mut cursors: Vec<String> = Vec::new();
    loop {
        let mut query = Vec::new();
        if let Some(project) = project {
            query.push(("project_id", project));
        }
        if let Some(enabled) = enabled {
            query.push(("enabled", if enabled { "true" } else { "false" }));
        }
        query.push(("limit", PAGE_SIZE));
        if let Some(cursor) = cursors.last() {
            query.push(("cursor", cursor.as_str()));
        }
        let mut body = client
            .request(Method::GET, &["api", "cron", "jobs"], &query, None, None)
            .await?
            .into_json()?;
        match body.get_mut("jobs").map(Value::take) {
            Some(Value::Array(page)) if page.iter().all(Value::is_object) => jobs.extend(page),
            _ => return Err(invalid_listing()),
        }
        match body.get("next_cursor") {
            Some(Value::Null) => return Ok(jobs),
            Some(Value::String(cursor)) if !cursors.contains(cursor) => {
                cursors.push(cursor.clone());
            }
            _ => return Err(invalid_listing()),
        }
    }
}

fn known_fields(job: &Value) -> Value {
    FIELDS
        .iter()
        .map(|field| ((*field).to_owned(), job[*field].clone()))
        .collect()
}

fn line(job: &Value) -> Result<String, CommandError> {
    let icon = if job["enabled"] == true {
        '\u{25cf}'
    } else {
        '\u{25cb}'
    };
    let id = filled(job, "id")?.ok_or_else(invalid_listing)?;
    let name = filled(job, "name")?.unwrap_or_default();
    let schedule = schedule(job)?.unwrap_or_else(|| "?".into());
    let last = filled(job, "last_status")?.unwrap_or_else(|| "never".into());
    Ok(format!(
        "  {icon} {id}  {name:<30} {schedule:<32} last: {last}\n"
    ))
}

fn schedule(job: &Value) -> Result<Option<String>, CommandError> {
    match job["schedule_type"].as_str() {
        // A bare expression is ambiguous without the zone it is read in.
        Some("cron") => {
            let zone = filled(job, "timezone")?.unwrap_or_default();
            Ok(filled(job, "cron_expr")?.map(|expression| format!("{expression} {zone}")))
        }
        Some("interval") => match &job["interval_seconds"] {
            Value::Null => Ok(None),
            seconds => {
                let seconds = seconds.as_i64().ok_or_else(invalid_listing)?;
                Ok((seconds != 0).then(|| format!("every {seconds}s")))
            }
        },
        _ => filled(job, "run_at")?
            .map(|stored| local_time(&stored))
            .transpose(),
    }
}

/// A stored instant in host local time, as Python's `isoformat` prints it.
fn local_time(stored: &str) -> Result<String, CommandError> {
    let local = DateTime::parse_from_rfc3339(stored)
        .map_err(|_| invalid_listing())?
        .with_timezone(&Local);
    let precision = if local.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    Ok(local.to_rfc3339_opts(precision, false))
}

/// A text field escaped for the terminal, or nothing when it is null or empty.
fn filled(job: &Value, field: &str) -> Result<Option<String>, CommandError> {
    match &job[field] {
        Value::Null => Ok(None),
        Value::String(text) => {
            Ok((!text.is_empty()).then(|| escape_terminal_text(text).into_owned()))
        }
        _ => Err(invalid_listing()),
    }
}

fn invalid_listing() -> CommandError {
    CommandError::connection("invalid cron job listing")
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn refused(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr,
        ..OperatorOutput::default()
    }
}

/// A usage error as Click prints it, under the usage line that starts `help`.
fn misused(help: &str, message: &str) -> OperatorOutput {
    let usage = help.lines().next().unwrap_or_default();
    let command = usage
        .trim_start_matches("Usage: ")
        .split(" [OPTIONS]")
        .next()
        .unwrap_or_default();
    let message = escape_terminal_text(message);
    refused(format!(
        "{usage}\nTry '{command} --help' for help.\n\nError: {message}\n"
    ))
}
