//! Dormant `tasks suggest`: the next task to work on (`cli/tasks/ai.py`). Python scores the
//! ready queue itself, so this reads the same queue, one children lookup per ready task and
//! the chosen task's full record through the native tools, and scores as Python does.

use std::path::Path;

use reqwest::Method;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::listing::{click_error, split_option};
use super::{
    escape_terminal_multiline, escape_terminal_text, get_task, OperatorClient, OperatorOutput,
    TaskLookup,
};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const READY_TOOL: &[&str] = &["api", "mcp", "gobby-tasks", "tools", "list_ready_tasks"];
const LIST_TOOL: &[&str] = &["api", "mcp", "gobby-tasks", "tools", "list_tasks"];
/// Python reads at most this many ready tasks.
const READY_LIMIT: usize = 50;
/// Keys the full `get_task` record appends after `Task.to_dict()`.
const DETAIL_KEYS: [&str; 4] = [
    "dependencies",
    "candidate_sent_at",
    "receipts",
    "attestations",
];

struct Options<'a> {
    task_type: Option<&'a str>,
    prefer_subtasks: bool,
    json: bool,
}

/// One ready task, checked before any further read.
struct Ready {
    id: Uuid,
    title: Value,
    priority: i64,
    category: Option<String>,
    /// `(4 - priority) * 10`, plus 10 for a category.
    score: i64,
}

pub(super) async fn run(
    arguments: &[String],
    _cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    suggest(&options, client).await.unwrap_or_else(|mut error| {
        error.message = escape_terminal_text(&error.message).into_owned();
        OperatorOutput::from_error(error)
    })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut options = Options {
        task_type: None,
        prefer_subtasks: true,
        json: false,
    };
    let mut arguments = arguments.iter().map(String::as_str);
    let mut only_positionals = false;
    let mut extra = None;
    while let Some(argument) = arguments.next() {
        if only_positionals || argument == "-" || !argument.starts_with('-') {
            extra = extra.or(Some(argument));
            continue;
        }
        if argument == "--" {
            only_positionals = true;
            continue;
        }
        let (flag, attached) = split_option(argument);
        match flag {
            "--type" | "-t" => {
                options.task_type =
                    Some(attached.or_else(|| arguments.next()).ok_or_else(|| {
                        click_error(&format!("Option '{flag}' requires an argument."))
                    })?);
            }
            "--no-prefer-subtasks" | "--json" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--no-prefer-subtasks" => options.prefer_subtasks = false,
            "--json" => options.json = true,
            "--help" => return Err(help()),
            _ => {
                let long_options = &["--help", "--json", "--no-prefer-subtasks", "--type"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
        }
    }
    if let Some(extra) = extra {
        return Err(usage(&format!("Got unexpected extra argument ({extra})")));
    }
    Ok(options)
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks suggest [OPTIONS]\nTry 'gobby tasks suggest --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    stdout(
        concat!(
            "Usage: gobby tasks suggest [OPTIONS]\n\n",
            "  Suggest the next task to work on based on priority and readiness.\n\n",
            "Options:\n",
            "  -t, --type TEXT       Filter by task type\n",
            "  --no-prefer-subtasks  Don't prefer leaf tasks over parents\n",
            "  --json                Output as JSON\n",
            "  --help                Show this message and exit.\n",
        )
        .to_owned(),
    )
}

async fn suggest(
    options: &Options<'_>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    // Python passes no project to either read, so suggest covers every project.
    let mut arguments = Map::new();
    if let Some(task_type) = options.task_type {
        arguments.insert("task_type".into(), json!(task_type));
    }
    arguments.insert("limit".into(), json!(READY_LIMIT));
    arguments.insert("all_projects".into(), json!(true));
    let listed = tasks(client, READY_TOOL, Value::Object(arguments), "ready").await?;
    if listed.len() > READY_LIMIT {
        return Err(invalid());
    }
    let ready = listed
        .iter()
        .map(Ready::read)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    if ready.is_empty() {
        return Ok(stdout(if options.json {
            "{\"suggestion\": null, \"reason\": \"No ready tasks found\"}\n".to_owned()
        } else {
            "No ready tasks found.\n".to_owned()
        }));
    }
    let mut scored = Vec::with_capacity(ready.len());
    for task in ready {
        let lookup = json!({
            "parent_task_id": task.id.to_string(),
            "closed": false,
            "limit": 1,
            "all_projects": true,
        });
        let leaf = tasks(client, LIST_TOOL, lookup, "children")
            .await?
            .is_empty();
        let score = if options.prefer_subtasks && leaf {
            task.score.checked_add(25).ok_or_else(invalid)?
        } else {
            task.score
        };
        scored.push((task, score, leaf));
    }
    // A stable sort, as Python's: equal scores keep ready-queue order.
    scored.sort_by_key(|(_, score, _)| std::cmp::Reverse(*score));
    let (best, best_score, leaf) = &scored[0];
    let mut reasons = Vec::new();
    if best.priority == 1 {
        reasons.push("high priority".to_owned());
    }
    if *leaf {
        reasons.push("actionable leaf task".to_owned());
    }
    if let Some(category) = &best.category {
        reasons.push(format!("has category ({category})"));
    }
    let reason = format!(
        "Selected because: {}",
        if reasons.is_empty() {
            "best available option".to_owned()
        } else {
            reasons.join(", ")
        }
    );
    let id = best.id.to_string();
    let mut record = match get_task(client, None, &id, false).await? {
        TaskLookup::Found(record) => record,
        TaskLookup::Missing(message) => return Err(CommandError { code: 1, message }),
    };
    let fields = record
        .as_object_mut()
        .filter(|fields| fields.get("id") == Some(&json!(id)))
        .ok_or_else(|| CommandError::connection("invalid task record response"))?;
    let alternatives = scored.iter().skip(1).take(3);
    if options.json {
        for key in DETAIL_KEYS {
            fields.shift_remove(key);
        }
        let alternatives: Vec<Value> = alternatives
            .map(|(task, score, _)| {
                json!({"task_id": task.id.to_string(), "title": task.title, "score": score})
            })
            .collect();
        return OperatorOutput::json(&json!({
            "suggestion": record,
            "score": best_score,
            "reason": reason,
            "alternatives": alternatives,
        }));
    }
    let malformed = || CommandError::connection("invalid task record response");
    let title = text(&record["title"]).ok_or_else(malformed)?;
    let priority = record["priority"].as_i64().ok_or_else(malformed)?;
    let state = record["state"]["name"].as_str().ok_or_else(malformed)?;
    let mut output = format!(
        "Suggested next task:\n\n  {id}\n  {}\n  Priority: {priority} | State: {}\n",
        escape_terminal_text(title),
        escape_terminal_text(state),
    );
    let description = text(&record["description"]).ok_or_else(malformed)?;
    if !description.is_empty() {
        let mut preview: String = description.chars().take(200).collect();
        if description.chars().count() > 200 {
            preview.push_str("...");
        }
        output.push_str(&format!("\n  {}\n", escape_terminal_multiline(&preview)));
    }
    output.push_str(&format!("\n  {}\n", escape_terminal_text(&reason)));
    if scored.len() > 1 {
        output.push_str("\nAlternatives:\n");
        for (task, _, _) in alternatives {
            let title: String = text(&task.title)
                .unwrap_or_default()
                .chars()
                .take(50)
                .collect();
            output.push_str(&format!(
                "  {}: {}\n",
                &task.id.to_string()[..12],
                escape_terminal_text(&title),
            ));
        }
    }
    Ok(stdout(output))
}

impl Ready {
    /// Read a brief ready row; `None` when a field has the wrong type or the score overflows.
    fn read(row: &Value) -> Option<Self> {
        let id = Uuid::parse_str(row["id"].as_str()?).ok()?;
        let title = row.get("title").cloned().unwrap_or(Value::Null);
        text(&title)?;
        let priority = row["priority"].as_i64()?;
        let category = match &row["category"] {
            Value::Null => None,
            category => Some(category.as_str()?).filter(|category| !category.is_empty()),
        };
        let score = 4i64.checked_sub(priority)?.checked_mul(10)?;
        let score = if category.is_some() {
            score.checked_add(10)?
        } else {
            score
        };
        Some(Self {
            id,
            title,
            priority,
            category: category.map(str::to_owned),
            score,
        })
    }
}

/// The `tasks` of a native listing. A refusal is `{"error", "tasks": [], "count": 0}`, so
/// an error is a failure, never an empty list.
async fn tasks(
    client: &OperatorClient,
    tool: &[&str],
    arguments: Value,
    what: &str,
) -> Result<Vec<Value>, CommandError> {
    let mut reply = client
        .request(Method::POST, tool, &[], None, Some(&arguments))
        .await?
        .into_json()?;
    let mut result = reply.get_mut("result").map(Value::take);
    let fallback = format!("{what} task lookup failed");
    // Only an explicit `success: false` is a refusal; any other envelope is malformed.
    match reply.get("success") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err(failure(&reply, &fallback)),
        _ => return Err(invalid()),
    }
    let result = result.as_mut().ok_or_else(invalid)?;
    if result.get("error").is_some() {
        return Err(failure(result, &fallback));
    }
    match result.get_mut("tasks").map(Value::take) {
        Some(Value::Array(tasks)) => Ok(tasks),
        _ => Err(invalid()),
    }
}

/// A string field, with `null` read as empty, as Python's falsy checks do.
fn text(value: &Value) -> Option<&str> {
    match value {
        Value::Null => Some(""),
        value => value.as_str(),
    }
}

fn failure(body: &Value, fallback: &str) -> CommandError {
    CommandError {
        code: 1,
        message: body["error"].as_str().unwrap_or(fallback).to_owned(),
    }
}

fn invalid() -> CommandError {
    CommandError::connection("invalid task suggestion response")
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
