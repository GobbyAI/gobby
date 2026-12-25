//! Dormant `tasks blocked`: the blocked queue with each task's blockers
//! (`blocked_tasks_impl` in `cli/tasks/_crud_listing.py`).

use std::path::Path;

use reqwest::Method;
use serde_json::{json, Value};

use super::listing::{click_error, click_usage, split_option};
use super::{escape_terminal_text, get_task, OperatorClient, OperatorOutput, TaskLookup};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const LIST_PATH: &[&str] = &["api", "operator", "tasks", "list"];
/// The route adds these names to each tree node; Python's tree carries none of them.
const ROUTE_NAMES: &[&str] = &["ref", "title", "task_type"];

struct Options<'a> {
    project: Option<&'a str>,
    limit: i64,
    json: bool,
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
    blocked(options, cwd, client)
        .await
        .unwrap_or_else(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            OperatorOutput::from_error(error)
        })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut options = Options {
        project: None,
        limit: 20,
        json: false,
    };
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            if let Some(extra) = arguments.next() {
                return Err(usage(&format!("Got unexpected extra argument ({extra})")));
            }
            break;
        }
        let (flag, attached) = split_option(argument);
        let mut value = || {
            attached
                .or_else(|| arguments.next())
                .ok_or_else(|| click_error(&format!("Option '{flag}' requires an argument.")))
        };
        match flag {
            "--limit" | "-n" => {
                let limit = value()?;
                options.limit = limit.parse().map_err(|_| {
                    usage(&format!(
                        "Invalid value for '--limit' / '-n': '{limit}' is not a valid integer."
                    ))
                })?;
            }
            "--project" | "-p" => options.project = Some(value()?),
            "--json" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--json" => options.json = true,
            "--help" => return Err(help()),
            _ if flag.starts_with('-') && flag != "-" => {
                let long_options = &["--help", "--json", "--limit", "--project"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
            _ => return Err(usage(&format!("Got unexpected extra argument ({flag})"))),
        }
    }
    Ok(options)
}

fn usage(message: &str) -> OperatorOutput {
    click_usage("blocked", message)
}

fn help() -> OperatorOutput {
    OperatorOutput {
        stdout: concat!(
            "Usage: gobby tasks blocked [OPTIONS]\n\n",
            "  List blocked tasks with what blocks them.\n\n",
            "Options:\n",
            "  -n, --limit INTEGER  Max results\n",
            "  -p, --project TEXT   Filter by project (name or UUID)\n",
            "  --json               Output as JSON\n",
            "  --help               Show this message and exit.\n",
        )
        .to_owned(),
        ..OperatorOutput::default()
    }
}

async fn blocked(
    options: Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, options.project).await?;
    let request = json!({
        "queue": "blocked",
        "limit": options.limit,
        "all_projects": project.is_none(),
        "include_ancestors": false,
        "display": false,
    });
    let mut reply = client
        .request(
            Method::POST,
            LIST_PATH,
            &[],
            project.as_deref(),
            Some(&request),
        )
        .await?
        .into_json()?;
    let rows = match reply.get_mut("rows").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => return Err(CommandError::connection("invalid task list response")),
    };

    if options.json {
        let mut result = Vec::with_capacity(rows.len());
        for task in rows {
            let blocked_by = blockers(client, &task).await?;
            result.push(json!({"task": task, "blocked_by": blocked_by}));
        }
        return OperatorOutput::json(&Value::Array(result));
    }
    if rows.is_empty() {
        return Ok(stdout("No blocked tasks found.\n".to_owned()));
    }
    let mut text = format!("Found {} blocked tasks:\n", rows.len());
    for task in &rows {
        let blocked_by = blockers(client, task).await?;
        text.push_str(&format!(
            "\n\u{25cb} {}: {}\n",
            short(task_id(task)?),
            escape_terminal_text(task["title"].as_str().unwrap_or_default())
        ));
        if blocked_by.is_empty() {
            continue;
        }
        text.push_str("  Blocked by:\n");
        for blocker in &blocked_by {
            let Some(id) = blocker["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            let line = match get_task(client, None, id, true).await {
                Ok(TaskLookup::Found(found)) => format!(
                    "{} {}: {}",
                    if closed(&found) {
                        '\u{2713}'
                    } else {
                        '\u{25cb}'
                    },
                    short(id),
                    escape_terminal_text(found["title"].as_str().unwrap_or_default())
                ),
                // Python reports any failed lookup as missing (`except Exception`).
                Ok(TaskLookup::Missing(_)) | Err(_) => format!("? {}: (not found)", short(id)),
            };
            text.push_str(&format!("    {line}\n"));
        }
    }
    Ok(stdout(text))
}

/// The task's upstream tree as Python's `get_dependency_tree` shapes it.
async fn blockers(client: &OperatorClient, task: &Value) -> Result<Vec<Value>, CommandError> {
    let id = task_id(task)?;
    let mut tree = client
        .request(
            Method::GET,
            &["api", "tasks", id, "dependencies"],
            &[("direction", "blockers")],
            None,
            None,
        )
        .await?
        .into_json()?;
    let mut blockers = match tree.get_mut("blockers").map(Value::take) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(blockers)) => blockers,
        Some(_) => return Err(CommandError::connection("invalid dependency tree response")),
    };
    blockers.iter_mut().for_each(without_route_names);
    Ok(blockers)
}

fn without_route_names(node: &mut Value) {
    let Some(node) = node.as_object_mut() else {
        return;
    };
    node.retain(|key, _| !ROUTE_NAMES.contains(&key.as_str()));
    for branch in ["blockers", "blocking"] {
        if let Some(Value::Array(children)) = node.get_mut(branch) {
            children.iter_mut().for_each(without_route_names);
        }
    }
}

fn task_id(task: &Value) -> Result<&str, CommandError> {
    task["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CommandError::connection("invalid task list response"))
}

fn short(id: &str) -> String {
    escape_terminal_text(&id.chars().take(8).collect::<String>()).into_owned()
}

/// `is_task_closed` in `tasks/state_semantics.py`.
fn closed(task: &Value) -> bool {
    let stamped = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    let state = &task["state"];
    state["is_closed"] == true || stamped(&state["closed_at"]) || stamped(&task["closed_at"])
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
