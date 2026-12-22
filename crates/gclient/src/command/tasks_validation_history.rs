//! Dormant `tasks validation-history` (`cli/tasks/_crud_detail.py`): resolve the task as
//! `tasks show` does, then read its iterations through the native `get_validation_history`.

use std::path::Path;

use reqwest::Method;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::listing::{click_error, split_option};
use super::{
    escape_terminal_multiline, escape_terminal_text, resolve_task, server_error, OperatorClient,
    OperatorOutput, Resolution,
};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const HISTORY_TOOL: &[&str] = &[
    "api",
    "mcp",
    "gobby-tasks",
    "tools",
    "get_validation_history",
];
const ISSUE_TYPES: [&str; 5] = [
    "test_failure",
    "lint_error",
    "acceptance_gap",
    "type_error",
    "security",
];
const ISSUE_SEVERITIES: [&str; 3] = ["blocker", "major", "minor"];

struct Options<'a> {
    task: &'a str,
    json: bool,
}

/// One iteration, checked and rebuilt in Python's key order.
struct Iteration {
    iteration: i64,
    status: String,
    feedback: Option<String>,
    issues: Vec<Value>,
    created_at: String,
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    history(&options, cwd, client)
        .await
        .unwrap_or_else(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            OperatorOutput::from_error(error)
        })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut json = false;
    let mut positionals = Vec::new();
    let mut only_positionals = false;
    for argument in arguments.iter().map(String::as_str) {
        if only_positionals || argument == "-" || !argument.starts_with('-') {
            positionals.push(argument);
            continue;
        }
        if argument == "--" {
            only_positionals = true;
            continue;
        }
        let (flag, attached) = split_option(argument);
        match flag {
            "--json" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--json" => json = true,
            "--help" => return Err(help()),
            _ => {
                let long_options = &["--help", "--json"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
        }
    }
    match positionals.as_slice() {
        [] => Err(usage("Missing argument 'TASK'.")),
        [task] => Ok(Options { task, json }),
        [_, extra, ..] => Err(usage(&format!("Got unexpected extra argument ({extra})"))),
    }
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks validation-history [OPTIONS] TASK\nTry 'gobby tasks validation-history --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    stdout(
        concat!(
            "Usage: gobby tasks validation-history [OPTIONS] TASK\n\n",
            "  View historical validation records for a task.\n\n",
            "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.\n\n",
            "Options:\n",
            "  --json  Output as JSON\n",
            "  --help  Show this message and exit.\n",
        )
        .to_owned(),
    )
}

async fn history(
    options: &Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (task, project) = match resolve_task(options.task, cwd, client).await? {
        Resolution::Found { task, project } => (task, project),
        Resolution::Unresolved(output) => return Ok(output),
    };
    let id = task["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(invalid)?
        .to_string();
    let reply = client
        .request(
            Method::POST,
            HISTORY_TOOL,
            &[],
            project.as_deref(),
            Some(&json!({"task_id": id})),
        )
        .await?;
    server_error(&reply)?;
    let mut reply = reply.into_json()?;
    // Only an explicit `success: false` is a refusal; any other envelope is malformed.
    match reply.get("success") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => {
            return Err(CommandError {
                code: 1,
                message: reply["error"]
                    .as_str()
                    .unwrap_or("validation history lookup failed")
                    .to_owned(),
            });
        }
        _ => return Err(invalid()),
    }
    let result = reply
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(invalid)?;
    if result["task_id"].as_str() != Some(id.as_str()) {
        return Err(invalid());
    }
    let iterations = result["iterations"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(Iteration::read)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    if options.json {
        let iterations: Vec<Value> = iterations.iter().map(Iteration::python_shape).collect();
        return OperatorOutput::json(&json!({"task_id": id, "iterations": iterations}));
    }
    if iterations.is_empty() {
        return Ok(stdout(format!(
            "No validation history for task {}\n",
            &id[..8]
        )));
    }
    let mut text = format!("Validation history for {}:\n", &id[..8]);
    for it in &iterations {
        text.push_str(&format!(
            "\n  Iteration {}: {}\n",
            it.iteration,
            escape_terminal_text(&it.status)
        ));
        if let Some(feedback) = it
            .feedback
            .as_deref()
            .filter(|feedback| !feedback.is_empty())
        {
            let preview = if feedback.chars().count() > 100 {
                format!("{}...", feedback.chars().take(100).collect::<String>())
            } else {
                feedback.to_owned()
            };
            text.push_str(&format!(
                "    Feedback: {}\n",
                escape_terminal_multiline(&preview)
            ));
        }
        if !it.issues.is_empty() {
            text.push_str(&format!("    Issues: {}\n", it.issues.len()));
        }
        // Python prints `str(datetime)`: the isoformat with a space before the time.
        text.push_str(&format!(
            "    Created: {} {}\n",
            &it.created_at[..10],
            &it.created_at[11..]
        ));
    }
    Ok(stdout(text))
}

impl Iteration {
    fn read(row: &Value) -> Option<Self> {
        let feedback = match &row["feedback"] {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => return None,
        };
        let created_at = row["created_at"].as_str()?;
        if !isoformat(created_at) {
            return None;
        }
        Some(Self {
            iteration: row["iteration"].as_i64()?,
            status: row["status"].as_str()?.to_owned(),
            feedback,
            issues: row["issues"]
                .as_array()?
                .iter()
                .map(issue)
                .collect::<Option<Vec<_>>>()?,
            created_at: created_at.to_owned(),
        })
    }

    fn python_shape(&self) -> Value {
        json!({
            "iteration": self.iteration,
            "status": self.status,
            "feedback": self.feedback,
            "issues": self.issues,
            "created_at": self.created_at,
        })
    }
}

/// `Issue.from_dict(data).to_dict()`: closed enums, a title, and the seven keys in order.
fn issue(data: &Value) -> Option<Value> {
    let data = data.as_object()?;
    let kind = data
        .get("type")?
        .as_str()
        .filter(|kind| ISSUE_TYPES.contains(kind))?;
    let severity = data
        .get("severity")?
        .as_str()
        .filter(|severity| ISSUE_SEVERITIES.contains(severity))?;
    let mut issue = Map::new();
    issue.insert("type".into(), json!(kind));
    issue.insert("severity".into(), json!(severity));
    issue.insert("title".into(), data.get("title")?.clone());
    for key in ["location", "details", "suggested_fix"] {
        issue.insert(key.into(), data.get(key).cloned().unwrap_or(Value::Null));
    }
    issue.insert(
        "recurring_count".into(),
        data.get("recurring_count").cloned().unwrap_or(json!(0)),
    );
    Some(Value::Object(issue))
}

/// Python's `isoformat()` of an aware time: `YYYY-MM-DDTHH:MM:SS[.ffffff]+HH:MM`.
fn isoformat(text: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(text).is_ok()
        && text.len() >= 25
        && text.as_bytes().get(10) == Some(&b'T')
}

fn invalid() -> CommandError {
    CommandError::connection("invalid validation history response")
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
