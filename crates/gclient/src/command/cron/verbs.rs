use std::fmt::Write as _;
use std::path::Path;

use chrono::DateTime;
use gobby_core::admission::json_decode_error;
use gobby_core::json::quote;
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::super::click::{Arguments, Click, ValueOption};
use super::super::comms::Console;
use super::super::operator::{OperatorClient, OperatorOutput, OperatorReply};
use super::super::rollback::python_repr;
use super::{escape_terminal_text, filled, known_fields, local_time, printed, CommandError};

const NAME: ValueOption = ValueOption {
    long: "--name",
    short: Some("-n"),
};
const SCHEDULE: ValueOption = ValueOption {
    long: "--schedule",
    short: Some("-s"),
};
const ACTION: ValueOption = ValueOption {
    long: "--action-type",
    short: Some("-t"),
};
const CONFIG: ValueOption = ValueOption {
    long: "--action-config",
    short: Some("-c"),
};
const PROJECT: ValueOption = ValueOption {
    long: "--project",
    short: Some("-p"),
};
const DESCRIPTION: ValueOption = ValueOption {
    long: "--description",
    short: Some("-d"),
};
const TIMEZONE: ValueOption = ValueOption {
    long: "--timezone",
    short: None,
};
const LIMIT: ValueOption = ValueOption {
    long: "--limit",
    short: Some("-n"),
};

const ADD_HELP: &str = "
  Add a new cron job.

Options:
  -n, --name TEXT                 Job name  [required]
  -s, --schedule TEXT             Cron expression (e.g., '0 7 * * *') or
                                  interval (e.g., '300s')  [required]
  -t, --action-type [shell|agent_spawn|pipeline|handler]
                                  Action type  [required]
  -c, --action-config TEXT        Action config as JSON string  [required]
  -p, --project TEXT              Project (name or UUID)
  --timezone TEXT                 Schedule timezone (default: the host's local
                                  zone)
  -d, --description TEXT          Job description
  --json                          Output as JSON
  --help                          Show this message and exit.
";
const EDIT_HELP: &str = "
  Edit a cron job's configuration.

Options:
  -n, --name TEXT           New name
  -s, --schedule TEXT       New schedule
  --enabled / --disabled    Set enabled state
  -c, --action-config TEXT  New action config (JSON)
  -d, --description TEXT    New description
  --json                    Output as JSON
  --help                    Show this message and exit.
";
const REMOVE_HELP: &str = "
  Remove a cron job.

Options:
  --yes   Confirm the action without prompting.
  --help  Show this message and exit.
";
const RUNS_HELP: &str = "
  Show run history for a cron job.

Options:
  -n, --limit INTEGER  Max runs to show
  --json               Output as JSON
  --help               Show this message and exit.
";
const JOB_OPTIONS: &str =
    "\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";

pub(super) async fn run(
    verb: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let command = format!("cron {verb}");
    let position = if verb == "add" { "" } else { " JOB_ID" };
    let usage = format!("Usage: gobby {command} [OPTIONS]{position}\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let result = execute(verb, arguments, &click, cwd, client).await;
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn execute(
    verb: &str,
    arguments: &[String],
    click: &Click<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let description;
    let (switches, values, help): (&[&str], &[ValueOption], &str) = match verb {
        "add" => (
            &["--json"],
            &[
                NAME,
                SCHEDULE,
                ACTION,
                CONFIG,
                PROJECT,
                TIMEZONE,
                DESCRIPTION,
            ],
            ADD_HELP,
        ),
        "edit" => (
            &["--json", "--enabled", "--disabled"],
            &[NAME, SCHEDULE, CONFIG, DESCRIPTION],
            EDIT_HELP,
        ),
        "remove" => (&["--yes"], &[], REMOVE_HELP),
        "runs" => (&["--json"], &[LIMIT], RUNS_HELP),
        _ => {
            let text = match verb {
                "park" => "Pause scheduling for a system-managed cron job.",
                "run" => "Trigger immediate execution of a cron job.",
                "toggle" => "Toggle a cron job enabled/disabled.",
                "wake" => "Resume scheduling for a parked system-managed cron job.",
                _ => unreachable!("cron verb selected by its group"),
            };
            description = format!("\n  {text}{JOB_OPTIONS}");
            (&["--json"], &[], &description)
        }
    };
    let options = match click.parse(arguments, switches, values) {
        Ok(options) => options,
        Err(output) => return Ok(output),
    };
    if options.has("--help") {
        return Ok(click.help(help));
    }
    let positions: &[&str] = if verb == "add" { &[] } else { &["JOB_ID"] };
    if let Err(output) = click.exact_positions(&options.positions, positions) {
        return Ok(output);
    }
    if verb == "add" {
        return add(&options, click, cwd, client).await;
    }
    let limit = match options.value("--limit") {
        Some(limit) => match limit.trim().parse::<i64>() {
            Ok(value) => value.to_string(),
            Err(_) => {
                return Ok(click.usage_error(&format!(
                    "Invalid value for '--limit' / '-n': {} is not a valid integer.",
                    python_repr(limit)
                )))
            }
        },
        None => String::from("20"),
    };
    if verb == "remove" && !options.has("--yes") {
        let confirmed = Console::stdin()
            .ok()
            .and_then(|mut console| {
                console
                    .confirm("Are you sure you want to remove this cron job?")
                    .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return Ok(refused("Aborted!\n".into()));
        }
    }
    let selector = options.positions[0];
    let target = match resolve(selector, client).await? {
        Some(target) => target,
        None => return Ok(missing(selector)),
    };
    let as_json = options.has("--json");
    match verb {
        "edit" => edit(&target, &options, client).await,
        "remove" => remove(&target, selector, client).await,
        "runs" => runs(&target, &limit, as_json, client).await,
        "run" => trigger(&target, as_json, client).await,
        "park" | "toggle" | "wake" => set_state(verb, &target, selector, as_json, client).await,
        _ => unreachable!("cron verb selected by its group"),
    }
}

struct Target {
    id: String,
    label: String,
    found_by_name: bool,
}

async fn resolve(selector: &str, client: &OperatorClient) -> Result<Option<Target>, CommandError> {
    if let Ok(id) = Uuid::parse_str(selector) {
        return Ok(Some(Target {
            id: id.to_string(),
            label: selector.to_owned(),
            found_by_name: false,
        }));
    }
    let reply = client
        .request(
            Method::GET,
            &["api", "cron", "jobs", "by-name"],
            &[("name", selector)],
            None,
            None,
        )
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = reply.into_json()?;
    let id = filled(&body["job"], "id")?.ok_or_else(invalid_response)?;
    let id = Uuid::parse_str(&id)
        .map_err(|_| invalid_response())?
        .to_string();
    Ok(Some(Target {
        label: id.clone(),
        id,
        found_by_name: true,
    }))
}

async fn request_job(
    client: &OperatorClient,
    method: Method,
    target: &Target,
    operation: Option<&str>,
    data: Option<&Value>,
) -> Result<OperatorReply, CommandError> {
    let mut path = vec!["api", "cron", "jobs", &target.id];
    path.extend(operation);
    client.request(method, &path, &[], None, data).await
}

async fn add(
    options: &Arguments<'_>,
    click: &Click<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let required = |option: ValueOption| {
        options.value(option.long).ok_or_else(|| {
            let short = option
                .short
                .expect("required cron options have a short spelling");
            click.usage_error(&format!("Missing option '{}' / '{short}'.", option.long))
        })
    };
    let name = match required(NAME) {
        Ok(value) => value,
        Err(output) => return Ok(output),
    };
    let schedule = match required(SCHEDULE) {
        Ok(value) => value,
        Err(output) => return Ok(output),
    };
    let action = match required(ACTION) {
        Ok(value) => value,
        Err(output) => return Ok(output),
    };
    if !matches!(action, "shell" | "agent_spawn" | "pipeline" | "handler") {
        return Ok(click.usage_error(&format!(
            "Invalid value for '--action-type' / '-t': {} is not one of 'shell', 'agent_spawn', 'pipeline', 'handler'.",
            python_repr(action)
        )));
    }
    let config = match required(CONFIG) {
        Ok(value) => value,
        Err(output) => return Ok(output),
    };
    let project = match options.value("--project").filter(|value| !value.is_empty()) {
        Some(reference) => match explicit_project(cwd, client, reference).await? {
            Some(project) => project,
            None => {
                return Ok(refused(format!(
                    "Project not found: {}\n",
                    escape_terminal_text(reference)
                )))
            }
        },
        None => client.resolve_project(cwd, None).await?.unwrap_or_default(),
    };
    let config = match action_config(config) {
        Ok(config) => config,
        Err(output) => return Ok(output),
    };
    let mut data = Map::new();
    apply_schedule(&mut data, schedule)?;
    data.extend([
        ("project_id".into(), json!(project)),
        ("name".into(), json!(name)),
        ("action_type".into(), json!(action)),
        ("action_config".into(), config),
        ("timezone".into(), json!(options.value("--timezone"))),
        ("description".into(), json!(options.value("--description"))),
    ]);
    let reply = client
        .request(
            Method::POST,
            &["api", "cron", "operator", "jobs"],
            &[],
            None,
            Some(&Value::Object(data)),
        )
        .await?;
    let body = schedule_reply(reply, Some(schedule))?;
    let job = response_object(&body, "job")?;
    job_output(job, options.has("--json"), || {
        let schedule = if job["schedule_type"] == "interval" {
            format!("every {}s", job["interval_seconds"])
        } else {
            format!("{} {}", text(job, "cron_expr")?, text(job, "timezone")?)
        };
        Ok(format!(
            "Created cron job: {}\n  Name: {}\n  Schedule: {schedule}\n  Action: {action}\n",
            text(job, "id")?,
            text(job, "name")?
        ))
    })
}

async fn explicit_project(
    cwd: &Path,
    client: &OperatorClient,
    reference: &str,
) -> Result<Option<String>, CommandError> {
    let Ok(id) = Uuid::parse_str(reference) else {
        return match client.resolve_project(cwd, Some(reference)).await {
            Err(error) if error.message.starts_with("unknown project: ") => Ok(None),
            result => result,
        };
    };
    let canonical = id.to_string();
    let reply = client
        .request(
            Method::GET,
            &["api", "projects", &canonical],
            &[],
            None,
            None,
        )
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = reply.into_json()?;
    if body["id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        != Some(id)
    {
        return Err(CommandError::connection(
            "invalid project ID in daemon response",
        ));
    }
    Ok(Some(canonical))
}

async fn edit(
    target: &Target,
    options: &Arguments<'_>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    if !target.found_by_name {
        let reply = request_job(client, Method::GET, target, None, None).await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(missing(&target.label));
        }
        reply.into_json()?;
    }
    let mut data = Map::new();
    for (option, field) in [("--name", "name"), ("--description", "description")] {
        if let Some(value) = options.value(option) {
            data.insert(field.into(), json!(value));
        }
    }
    if let Some(enabled_switch) = options.last_switch(&["--enabled", "--disabled"]) {
        let enabled = enabled_switch == "--enabled";
        data.insert("enabled".into(), json!(enabled));
    }
    if let Some(config) = options.value("--action-config") {
        match action_config(config) {
            Ok(config) => {
                data.insert("action_config".into(), config);
            }
            Err(output) => return Ok(output),
        }
    }
    let schedule = options.value("--schedule");
    if let Some(schedule) = schedule {
        apply_schedule(&mut data, schedule)?;
    }
    if data.is_empty() {
        return Ok(refused("No changes specified.\n".into()));
    }
    let reply = request_job(
        client,
        Method::PATCH,
        target,
        None,
        Some(&Value::Object(data)),
    )
    .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(refused(format!(
            "Failed to update job: {}\n",
            escape_terminal_text(&target.label)
        )));
    }
    let body = schedule_reply(reply, schedule)?;
    let job = response_object(&body, "job")?;
    job_output(job, options.has("--json"), || {
        Ok(format!(
            "Updated cron job: {} ({})\n",
            text(job, "id")?,
            text(job, "name")?,
        ))
    })
}

async fn remove(
    target: &Target,
    selector: &str,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let reply = request_job(client, Method::DELETE, target, None, None).await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(missing(selector));
    }
    reply.into_json()?;
    Ok(printed(format!(
        "Removed cron job: {}\n",
        escape_terminal_text(selector)
    )))
}

async fn trigger(
    target: &Target,
    as_json: bool,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let reply = request_job(client, Method::POST, target, Some("run"), None)
        .await
        .map_err(|error| CommandError {
            code: 1,
            message: format!("Error: Daemon unavailable: {}", error.message),
        })?;
    let body = reply.into_json().map_err(|error| CommandError {
        code: 1,
        message: format!("Error: {}", error.message),
    })?;
    let run = body
        .get("run")
        .filter(|run| run.is_object())
        .ok_or_else(|| CommandError {
            code: 1,
            message: "Error: Daemon returned an invalid cron run response".into(),
        })?;
    if as_json {
        return OperatorOutput::json(run);
    }
    let id = escape_terminal_text(run["id"].as_str().unwrap_or("<unknown>"));
    Ok(printed(format!(
        "Triggered run {id} for job {}\n",
        escape_terminal_text(&target.label)
    )))
}

async fn set_state(
    verb: &str,
    target: &Target,
    selector: &str,
    as_json: bool,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let reply = request_job(client, Method::POST, target, Some(verb), None).await?;
    let status = reply.status;
    let body = match reply.into_json() {
        Ok(body) => body,
        Err(error) if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND => {
            let message = match status {
                StatusCode::NOT_FOUND => format!("Job not found: {selector}"),
                _ if verb == "toggle" && error.message == "System cron job is protected" => {
                    format!("Cron row {} is system-managed; use \u{60}gobby cron park <id>\u{60} or \u{60}gobby cron wake <id>\u{60} to control its schedule.", target.id)
                }
                _ => error.message,
            };
            return Ok(cron_error(&message, as_json));
        }
        Err(error) => return Err(error),
    };
    let job = response_object(&body, "job")?;
    job_output(job, as_json, || {
        let id = text(job, "id")?;
        let name = text(job, "name")?;
        Ok(match verb {
            "park" => format!("Parked system cron job {id} ({name})\n"),
            "wake" => format!("Woke system cron job {id} ({name})\n"),
            _ => {
                let enabled = job["enabled"].as_bool().ok_or_else(invalid_response)?;
                let state = if enabled { "enabled" } else { "disabled" };
                format!("Job {id} ({name}) is now {state}\n")
            }
        })
    })
}

async fn runs(
    target: &Target,
    limit: &str,
    as_json: bool,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let reply = client
        .request(
            Method::GET,
            &["api", "cron", "operator", "jobs", &target.id, "runs"],
            &[("limit", limit)],
            None,
            None,
        )
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(missing(&target.label));
    }
    let body = reply.into_json()?;
    let entries = body["runs"].as_array().ok_or_else(invalid_response)?;
    if as_json {
        return OperatorOutput::json(&body["runs"]);
    }
    let name = text(response_object(&body, "job")?, "name")?;
    if entries.is_empty() {
        return Ok(printed(format!("No runs found for job {name}.\n")));
    }
    let mut stdout = format!("Runs for {name} ({}):\n\n", entries.len());
    for entry in entries {
        let id = text(entry, "id")?;
        let status = text(entry, "status")?;
        let icon = match status.as_str() {
            "completed" => "✓",
            "failed" => "✗",
            "running" => "→",
            "pending" => "○",
            "interrupted" => "↯",
            _ => "?",
        };
        let triggered = entry["triggered_at"]
            .as_str()
            .map(local_time)
            .transpose()?
            .unwrap_or_else(|| "?".into());
        let duration = duration(entry)?;
        writeln!(stdout, "  {icon} {id}  {status:<12} {triggered}{duration}")
            .expect("formatting into String");
    }
    Ok(printed(stdout))
}

fn duration(entry: &Value) -> Result<String, CommandError> {
    let (Some(start), Some(end)) = (entry["started_at"].as_str(), entry["completed_at"].as_str())
    else {
        return Ok(String::new());
    };
    let start = DateTime::parse_from_rfc3339(start).map_err(|_| invalid_response())?;
    let end = DateTime::parse_from_rfc3339(end).map_err(|_| invalid_response())?;
    let seconds = end
        .signed_duration_since(start)
        .num_microseconds()
        .ok_or_else(invalid_response)? as f64
        / 1_000_000.0;
    Ok(format!(" ({seconds:.1}s)"))
}

fn apply_schedule(data: &mut Map<String, Value>, schedule: &str) -> Result<(), CommandError> {
    let normalized = schedule.trim().to_ascii_lowercase();
    let interval = normalized
        .strip_suffix(['s', 'm', 'h'])
        .filter(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()));
    let fields = if let Some(interval) = interval {
        let multiplier = match normalized.as_bytes().last() {
            Some(b'm') => 60,
            Some(b'h') => 3600,
            _ => 1,
        };
        let seconds = interval
            .parse::<i64>()
            .ok()
            .and_then(|number| number.checked_mul(multiplier))
            .ok_or_else(|| invalid_schedule(schedule))?;
        [json!("interval"), Value::Null, json!(seconds)]
    } else {
        [json!("cron"), json!(schedule), Value::Null]
    };
    data.extend(
        ["schedule_type", "cron_expr", "interval_seconds"]
            .map(str::to_owned)
            .into_iter()
            .zip(fields),
    );
    Ok(())
}

fn schedule_reply(reply: OperatorReply, schedule: Option<&str>) -> Result<Value, CommandError> {
    if let Some(schedule) = schedule {
        if reply.status == StatusCode::BAD_REQUEST
            && reply.body.as_ref().and_then(|body| body["detail"].as_str())
                == Some("Invalid cron schedule")
        {
            return Err(invalid_schedule(schedule));
        }
    }
    reply.into_json()
}

fn invalid_schedule(schedule: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!(
            "Error: Invalid cron schedule: {}",
            escape_terminal_text(schedule)
        ),
    }
}

fn action_config(raw: &str) -> Result<Value, OperatorOutput> {
    serde_json::from_str(raw).map_err(|error| {
        let Some((position, description)) = json_decode_error(raw) else {
            return refused(format!("Invalid JSON for --action-config: {error}\n"));
        };
        let (line, column) = raw.chars().take(position).fold((1, 1), |(line, column), character| {
            if character == '\n' { (line + 1, 1) } else { (line, column + 1) }
        });
        refused(format!("Invalid JSON for --action-config: {description}: line {line} column {column} (char {position})\n"))
    })
}

fn job_output(
    job: &Value,
    as_json: bool,
    human: impl FnOnce() -> Result<String, CommandError>,
) -> Result<OperatorOutput, CommandError> {
    if as_json {
        OperatorOutput::json(&known_fields(job))
    } else {
        human().map(printed)
    }
}

fn response_object<'a>(body: &'a Value, field: &str) -> Result<&'a Value, CommandError> {
    body.get(field)
        .filter(|value| value.is_object())
        .ok_or_else(invalid_response)
}

fn text(value: &Value, field: &str) -> Result<String, CommandError> {
    value[field]
        .as_str()
        .map(|text| escape_terminal_text(text).into_owned())
        .ok_or_else(invalid_response)
}

fn invalid_response() -> CommandError {
    CommandError::connection("invalid cron response")
}

fn refused(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr,
        ..OperatorOutput::default()
    }
}

fn missing(selector: &str) -> OperatorOutput {
    refused(format!(
        "Job not found: {}\n",
        escape_terminal_text(selector)
    ))
}

fn cron_error(message: &str, as_json: bool) -> OperatorOutput {
    if as_json {
        OperatorOutput {
            exit: 1,
            stdout: format!(
                "{{\"success\": false, \"error\": {}}}\n",
                quote(message, true)
            ),
            ..OperatorOutput::default()
        }
    } else {
        refused(format!("Error: {}\n", escape_terminal_text(message)))
    }
}
