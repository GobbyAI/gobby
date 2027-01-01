//! Dormant operator task reads.

use std::path::Path;

use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    escape_terminal_multiline, escape_terminal_text, status_error, OperatorClient, OperatorOutput,
    OperatorReply,
};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

#[path = "tasks/backup.rs"]
pub(in crate::command) mod backup;

const TASK_TOOL: &[&str] = &["api", "mcp", "gobby-tasks", "tools", "get_task"];
const RESOLVE_PATH: &[&str] = &["api", "operator", "tasks", "resolve"];

/// Every subcommand Python's tasks group registers (src/gobby/cli/tasks/main.py:46-64, 67, 92,
/// 117, 186-190, 193, 236). Click answers "No such command" for any other word.
const PYTHON_COMMANDS: [&str; 25] = [
    "list",
    "ready",
    "blocked",
    "stats",
    "create",
    "show",
    "update",
    "close",
    "reopen",
    "delete",
    "de-escalate",
    "validation-history",
    "suggest",
    "search",
    "reindex",
    "backup",
    "restore",
    "compact",
    "dep",
    "label",
    "commit",
    "diff",
    "expand",
    "doctor",
    "clean",
];

/// The Python subcommands gclient does not port (map-v2 V2 owns them). Each is refused here
/// before any request instead of falling into the show usage.
const UNPORTED_COMMANDS: [&str; 12] = [
    "create",
    "update",
    "close",
    "reopen",
    "delete",
    "de-escalate",
    "reindex",
    "restore",
    "compact",
    "label",
    "expand",
    "clean",
];

/// Python's `gobby tasks --help` (recorded golden cli_v2_tasks_help). It lists every Python
/// subcommand, including the ones gclient refuses.
const TASKS_HELP: &str = "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...

  Manage development tasks.

Options:
  --help  Show this message and exit.

Commands:
  backup              Write current project tasks to a deterministic...
  blocked             List blocked tasks with what blocks them.
  clean               Fix data integrity issues (remove orphans).
  close               Close one or more tasks.
  commit              Manage commit links for tasks.
  compact             Task compaction commands.
  create              Create a new task.
  de-escalate         Return an escalated task to ready.
  delete              Delete one or more tasks.
  dep                 Manage task dependencies.
  diff                Show diff for all commits linked to a task.
  doctor              Validate task data integrity.
  expand              Compile and apply task expansion runs.
  label               Manage task labels.
  list                List tasks.
  ready               List tasks with no unresolved blocking dependencies.
  reindex             Rebuild the task search index.
  reopen              Reopen a task.
  restore             Non-destructively restore tasks from a JSONL backup.
  search              Search tasks using keyword search.
  show                Show details for a task.
  stats               Show task statistics.
  suggest             Suggest the next task to work on based on priority...
  update              Update a task.
  validation-history  View historical validation records for a task.
";

/// Options at the tasks group itself, whose only option is `--help`, answered as Click parses
/// them: no arguments print the help on stderr with exit 2, and a dash-led first word other than
/// '-' (a command name) or '--' (the end-of-options marker) is an option. Words after a
/// subcommand stay with that subcommand's parser.
fn group_options(arguments: &[String]) -> Option<OperatorOutput> {
    let Some(first) = arguments.first() else {
        return Some(OperatorOutput {
            exit: 2,
            stderr: TASKS_HELP.into(),
            ..OperatorOutput::default()
        });
    };
    if !first.starts_with('-') || first == "-" || first == "--" {
        return None;
    }
    Some(match listing::split_option(first) {
        ("--help", None) => OperatorOutput {
            exit: 0,
            stdout: TASKS_HELP.into(),
            ..OperatorOutput::default()
        },
        ("--help", Some(_)) => OperatorOutput {
            exit: 2,
            stderr: "Error: Option '--help' does not take a value.\n".into(),
            ..OperatorOutput::default()
        },
        (option, _) => group_usage(&no_such_option(option, &["--help"])),
    })
}

/// A tasks group parse error, as Click prints it: exit 2 under the group usage, nothing sent.
fn group_usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks [OPTIONS] COMMAND [ARGS]...\nTry 'gobby tasks --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

#[path = "tasks_listing.rs"]
mod listing;

#[path = "tasks_blocked.rs"]
mod blocked;

#[path = "tasks_stats.rs"]
mod stats;

#[path = "tasks_search.rs"]
mod search;

#[path = "tasks_suggest.rs"]
mod suggest;

#[path = "tasks_validation_history.rs"]
mod validation_history;

#[path = "tasks_diff.rs"]
mod diff;

#[path = "tasks_doctor.rs"]
mod doctor;

#[path = "tasks_relations.rs"]
mod relations;

#[cfg(test)]
#[path = "../../tests/tasks_ready_verb.rs"]
mod ready_tests;

#[cfg(test)]
#[path = "../../tests/tasks_blocked_verb.rs"]
mod blocked_tests;

#[cfg(test)]
#[path = "../../tests/tasks_stats_verb.rs"]
mod stats_tests;

#[cfg(test)]
#[path = "../../tests/tasks_search_verb.rs"]
mod search_tests;

#[cfg(test)]
#[path = "../../tests/tasks_suggest_verb.rs"]
mod suggest_tests;

#[cfg(test)]
#[path = "../../tests/tasks_validation_history_verb.rs"]
mod validation_history_tests;

#[cfg(test)]
#[path = "../../tests/tasks_diff_verb.rs"]
mod diff_tests;

#[cfg(test)]
#[path = "../../tests/tasks_doctor_verb.rs"]
mod doctor_tests;

/// Run the dormant tasks group using arguments after `tasks`.
pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    run_in_terminal(arguments, cwd, client, None).await
}

#[cfg(test)]
pub(crate) async fn run_recorded(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    run_in_terminal(
        arguments,
        cwd,
        client,
        Some(listing::Terminal {
            width: 80,
            color: false,
        }),
    )
    .await
}

async fn run_in_terminal(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
    terminal: Option<listing::Terminal>,
) -> OperatorOutput {
    if let Some(output) = group_options(arguments) {
        return output;
    }
    if let Some((verb, rest)) = arguments.split_first() {
        let listing = match verb.as_str() {
            "list" => Some(listing::Verb::List),
            "ready" => Some(listing::Verb::Ready),
            _ => None,
        };
        if let Some(verb) = listing {
            return listing::run(verb, rest, cwd, client, terminal).await;
        }
        if verb == "blocked" {
            return blocked::run(rest, cwd, client).await;
        }
        if verb == "stats" {
            return stats::run(rest, cwd, client).await;
        }
        if verb == "search" {
            return search::run(rest, cwd, client).await;
        }
        if verb == "validation-history" {
            return validation_history::run(rest, cwd, client).await;
        }
        if verb == "suggest" {
            return suggest::run(rest, cwd, client).await;
        }
        if verb == "diff" {
            return diff::run(rest, cwd, client).await;
        }
        if verb == "doctor" {
            return doctor::run(rest, client).await;
        }
        if verb == "dep" {
            return relations::dep(rest, cwd, client).await;
        }
        if verb == "commit" {
            return relations::commit(rest, cwd, client).await;
        }
        if UNPORTED_COMMANDS.contains(&verb.as_str()) {
            return group_usage(&format!("Command '{verb}' is not available in gclient."));
        }
        // Click reads a bare '-' as a command name; group_options answered every other dash
        // word except '--', which keeps the show path.
        if !PYTHON_COMMANDS.contains(&verb.as_str()) && (verb == "-" || !verb.starts_with('-')) {
            return group_usage(&format!("No such command '{verb}'."));
        }
    }
    let reference = match arguments {
        [verb, reference] if verb == "show" && !reference.starts_with('-') => reference,
        [verb, separator, reference] if verb == "show" && separator == "--" => reference,
        _ => {
            return OperatorOutput::from_error(CommandError::usage(
                "usage: gobby tasks show TASK_ID",
            ))
        }
    };
    show(reference.trim(), cwd, client)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn show(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (task, project) = match resolve_task(reference, cwd, client).await? {
        Resolution::Found { task, project } => (task, project),
        Resolution::Unresolved(output) => return Ok(output),
    };

    // The discovery card resolves blocker refs. Read full lifecycle fields only
    // for a card that shows a closed or escalated task.
    let state = &task["state"];
    let lifecycle = if flag(state, "is_closed") || flag(state, "is_escalated") {
        let id = required_text(&task, "id")?;
        match get_task(client, project.as_deref(), id, false).await? {
            TaskLookup::Found(details) => Some(details),
            TaskLookup::Missing(_) => None,
        }
    } else {
        None
    };
    render_show(&task, lifecycle.as_ref())
}

/// A task reference resolved as Python's `resolve_task_id` resolves it.
pub(in crate::command) enum Resolution {
    /// The brief task and the project the lookup ran in.
    Found {
        task: Value,
        project: Option<String>,
    },
    /// Python's message on stderr, exit 0.
    Unresolved(OperatorOutput),
}

pub(in crate::command) async fn resolve_task(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<Resolution, CommandError> {
    resolve_task_record(reference, cwd, client, true).await
}

async fn resolve_task_record(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
    brief: bool,
) -> Result<Resolution, CommandError> {
    if reference.is_empty() {
        return Ok(Resolution::Unresolved(not_found(
            "Error: Task reference cannot be empty".to_owned(),
        )));
    }
    let project = client.resolve_project(cwd, None).await?;
    let numeric = reference.bytes().all(|byte| byte.is_ascii_digit());
    let scoped = project.is_some()
        && (reference.starts_with('#')
            || numeric
            || (reference.contains('.')
                && reference.split('.').all(|part| {
                    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                })));
    let normalized = if scoped && numeric {
        Some(format!("#{reference}"))
    } else if !scoped && Uuid::parse_str(reference).is_err() {
        match resolve_prefix(client, reference).await? {
            PrefixOutcome::Found(id) => Some(id),
            PrefixOutcome::Unresolved(output) => return Ok(Resolution::Unresolved(output)),
        }
    } else {
        None
    };
    let reference = normalized.as_deref().unwrap_or(reference);
    let task = match get_task(client, project.as_deref(), reference, brief).await? {
        TaskLookup::Found(task) => task,
        TaskLookup::Missing(error) => {
            let reference = escape_terminal_text(reference);
            let message = if scoped {
                format!(
                    "Task '{reference}' not found: {}",
                    escape_terminal_text(&error)
                )
            } else {
                format!("Task '{reference}' not found")
            };
            return Ok(Resolution::Unresolved(not_found(message)));
        }
    };
    Ok(Resolution::Found { task, project })
}

enum PrefixOutcome {
    Found(String),
    Unresolved(OperatorOutput),
}

async fn resolve_prefix(
    client: &OperatorClient,
    prefix: &str,
) -> Result<PrefixOutcome, CommandError> {
    let reply = client
        .request(
            Method::POST,
            RESOLVE_PATH,
            &[],
            None,
            Some(&json!({"prefix": prefix})),
        )
        .await?;
    server_error(&reply)?;
    let reply = reply.into_json()?;
    let invalid = || CommandError::connection("invalid task prefix response");
    let count = reply["count"].as_u64().ok_or_else(invalid)?;
    let matches = reply["matches"].as_array().ok_or_else(invalid)?;
    if u64::try_from(matches.len()).ok() != Some(count.min(5)) {
        return Err(invalid());
    }
    if count == 0 {
        let prefix = escape_terminal_text(prefix);
        return Ok(PrefixOutcome::Unresolved(not_found(format!(
            "Task '{prefix}' not found"
        ))));
    }
    if count == 1 {
        let id = required_text(&matches[0], "id")?;
        return Ok(PrefixOutcome::Found(
            Uuid::parse_str(id).map_err(|_| invalid())?.to_string(),
        ));
    }
    let prefix = escape_terminal_text(prefix);
    let mut lines = vec![format!(
        "Ambiguous task ID '{prefix}' matches {count} tasks:"
    )];
    for row in matches {
        let id = escape_terminal_text(required_text(row, "id")?);
        let title = escape_terminal_text(required_text(row, "title")?);
        lines.push(format!("  {id}: {title}"));
    }
    if count > 5 {
        lines.push(format!("  ... and {} more", count - 5));
    }
    Ok(PrefixOutcome::Unresolved(not_found(lines.join("\n"))))
}

enum TaskLookup {
    Found(Value),
    Missing(String),
}

async fn get_task(
    client: &OperatorClient,
    project: Option<&str>,
    reference: &str,
    brief: bool,
) -> Result<TaskLookup, CommandError> {
    let arguments = json!({"task_id": reference, "brief": brief});
    let reply = client
        .request(Method::POST, TASK_TOOL, &[], project, Some(&arguments))
        .await?;
    server_error(&reply)?;
    let mut body = reply.into_json()?;
    let result = body.get("result").unwrap_or(&body);
    if result.get("found") == Some(&Value::Bool(false)) {
        let error = text(result, "error").unwrap_or("task not found");
        return Ok(TaskLookup::Missing(error.to_owned()));
    }
    if body["success"] != true {
        return Err(CommandError {
            code: 1,
            message: escape_terminal_text(text(result, "error").unwrap_or("task lookup failed"))
                .into_owned(),
        });
    }
    if !body["result"].is_object() {
        return Err(CommandError::connection("invalid task response"));
    }
    Ok(TaskLookup::Found(body["result"].take()))
}

fn render_show(task: &Value, lifecycle: Option<&Value>) -> Result<OperatorOutput, CommandError> {
    let state = &task["state"];
    let yes_no = |key| if flag(state, key) { "yes" } else { "no" };
    let field = |key| required_text(task, key).map(escape_terminal_text);
    let mut lines = vec![
        format!("Task: {}", field("title")?),
        format!("ID: {}", field("id")?),
    ];
    if let Some(sequence) = task["seq_num"].as_i64().filter(|sequence| *sequence != 0) {
        lines.push(format!("Ref: #{sequence}"));
    }
    let owner = escape_terminal_text(text(state, "claimed_by_session_id").unwrap_or("-"));
    let priority = task["priority"]
        .as_i64()
        .ok_or_else(|| CommandError::connection("invalid task priority in daemon response"))?;
    lines.extend([
        format!("Owner Session: {owner}"),
        format!("Blocked: {}", yes_no("is_blocked")),
        format!("Escalated: {}", yes_no("is_escalated")),
        format!("Closed: {}", yes_no("is_closed")),
        format!("Priority: {priority}"),
        format!("Type: {}", field("task_type")?),
        format!("Created: {}", field("created_at")?),
        format!("Updated: {}", field("updated_at")?),
    ]);
    let detail = lifecycle.map_or(state, |detail| &detail["state"]);
    for (key, label) in [
        ("closed_at", "Closed At"),
        ("closed_reason", "Closed Reason"),
        ("closed_in_session_id", "Closed In Session"),
        ("closed_commit_sha", "Closed Commit"),
        ("escalated_at", "Escalated At"),
        ("escalation_reason", "Escalation Reason"),
    ] {
        if let Some(value) = text(detail, key).map(escape_terminal_text) {
            lines.push(format!("{label}: {value}"));
        }
    }
    if let Some(labels) = task["labels"]
        .as_array()
        .filter(|labels| !labels.is_empty())
    {
        let labels = labels
            .iter()
            .filter_map(Value::as_str)
            .map(escape_terminal_text)
            .collect::<Vec<_>>();
        lines.push(format!("Labels: {}", labels.join(", ")));
    }
    if let Some(dependencies) = task["dependencies"]["blocked_by"].as_array() {
        let mut blockers = dependencies
            .iter()
            .filter(|row| !flag(&row["state"], "is_closed"))
            .filter_map(|row| Some((text(row, "id").unwrap_or_default(), text(row, "ref")?)))
            .collect::<Vec<_>>();
        blockers.sort_by_key(|(id, _)| *id);
        if !blockers.is_empty() {
            let references = blockers
                .into_iter()
                .map(|(_, reference)| escape_terminal_text(reference))
                .collect::<Vec<_>>();
            lines.push(format!("Blocked By: {}", references.join(", ")));
        }
    }
    if let Some(description) = text(task, "description") {
        lines.extend([
            String::new(),
            escape_terminal_multiline(description).into_owned(),
        ]);
    }
    let mut stdout = lines.join("\n");
    stdout.push('\n');
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

fn flag(value: &Value, key: &str) -> bool {
    value[key].as_bool().unwrap_or(false)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

fn required_text<'a>(value: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    value[key]
        .as_str()
        .ok_or_else(|| CommandError::connection(format!("invalid task {key} in daemon response")))
}

/// Any 5xx is described by its status alone, because its body can quote backend output.
fn server_error(reply: &OperatorReply) -> Result<(), CommandError> {
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    Ok(())
}

fn not_found(message: String) -> OperatorOutput {
    OperatorOutput {
        stderr: format!("{message}\n"),
        ..OperatorOutput::default()
    }
}
