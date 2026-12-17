//! Dormant `tasks list` argument and output contract.

use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::path::Path;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{not_found, OperatorClient, OperatorOutput};
use crate::command::CommandError;

#[path = "tasks_list_render.rs"]
mod render;

const LIST_PATH: &[&str] = &["api", "operator", "tasks", "list"];
const STATES: &[&str] = &[
    "blocked",
    "closed",
    "deferred",
    "escalated",
    "in_progress",
    "needs_human",
    "open",
];

pub(super) struct Terminal {
    pub width: usize,
    pub color: bool,
}

impl Terminal {
    fn current() -> Self {
        let color = io::stdout().is_terminal();
        let width = std::env::var("COLUMNS")
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .filter(|&width| width > 0)
            .or_else(|| {
                color
                    .then(crossterm::terminal::size)
                    .and_then(Result::ok)
                    .map(|(columns, _)| usize::from(columns))
                    .filter(|&width| width > 0)
            })
            .unwrap_or(100);
        Self { width, color }
    }
}

#[derive(Deserialize)]
struct Listing {
    rows: Vec<Value>,
    ancestors: Vec<Value>,
    #[serde(default)]
    projects: HashMap<String, String>,
    #[serde(default)]
    sessions: HashMap<String, String>,
}

#[derive(Default)]
struct Options<'a> {
    state: Option<&'a str>,
    project: Option<&'a str>,
    limit: i64,
    claimed: bool,
    unclaimed: bool,
    active: bool,
    closed: bool,
    escalated: bool,
    ready: bool,
    blocked: bool,
    group: bool,
    json: bool,
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
    terminal: Option<Terminal>,
) -> OperatorOutput {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    match list(options, cwd, client, terminal).await {
        Ok(output) => output,
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut options = Options {
        limit: 50,
        ..Options::default()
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
                .ok_or_else(|| usage(&format!("Option '{flag}' requires an argument.")))
        };
        match flag {
            "--state" => {
                let state = value()?;
                if !STATES.contains(&state) {
                    return Err(invalid_choice(flag, state, STATES));
                }
                options.state = Some(state);
            }
            "--project" | "-p" => options.project = Some(value()?),
            "--limit" | "-l" => {
                let limit = value()?;
                options.limit = limit.parse().map_err(|_| {
                    usage(&format!(
                        "Invalid value for '--limit' / '-l': '{limit}' is not a valid integer."
                    ))
                })?;
            }
            "--group" => {
                let group = value()?;
                if group != "project" {
                    return Err(invalid_choice(flag, group, &["project"]));
                }
                options.group = true;
            }
            _ => {
                let target = match flag {
                    "--active" => &mut options.active,
                    "--closed" => &mut options.closed,
                    "--claimed" => &mut options.claimed,
                    "--unclaimed" => &mut options.unclaimed,
                    "--escalated" => &mut options.escalated,
                    "--ready" => &mut options.ready,
                    "--blocked" => &mut options.blocked,
                    "--json" => &mut options.json,
                    "--help" if attached.is_none() => return Err(help()),
                    _ if flag.starts_with('-') => {
                        return Err(usage(&format!("No such option: {flag}")))
                    }
                    _ => return Err(usage(&format!("Got unexpected extra argument ({flag})"))),
                };
                if attached.is_some() {
                    return Err(usage(&format!("Option '{flag}' does not take a value.")));
                }
                *target = true;
            }
        }
    }
    check_filters(&options)?;
    Ok(options)
}

fn split_option(argument: &str) -> (&str, Option<&str>) {
    if argument.starts_with("--") {
        return argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
    }
    for flag in ["-p", "-l"] {
        if let Some(value) = argument
            .strip_prefix(flag)
            .filter(|value| !value.is_empty())
        {
            return (flag, Some(value));
        }
    }
    (argument, None)
}

fn check_filters(options: &Options<'_>) -> Result<(), OperatorOutput> {
    let Options {
        state,
        ready,
        blocked,
        closed,
        escalated,
        claimed,
        unclaimed,
        active,
        ..
    } = *options;
    if state.is_some() && (ready || blocked || closed || escalated) {
        return Err(usage(
            "--state cannot be combined with --ready, --blocked, --closed, or --escalated.",
        ));
    }
    let conflict = if ready && blocked {
        "--ready and --blocked are mutually exclusive."
    } else if claimed && unclaimed {
        "--claimed and --unclaimed are mutually exclusive."
    } else if [active, closed, escalated]
        .into_iter()
        .filter(|flag| *flag)
        .count()
        > 1
    {
        "--active, --closed, and --escalated are mutually exclusive."
    } else if (ready || blocked) && (active || claimed || unclaimed || closed || escalated) {
        "--ready/--blocked cannot be combined with --active, --claimed, --unclaimed, --closed, or --escalated."
    } else {
        return Ok(());
    };
    Err(not_found(format!("Error: {conflict}")))
}

fn invalid_choice(flag: &str, value: &str, choices: &[&str]) -> OperatorOutput {
    if let [choice] = choices {
        return usage(&format!(
            "Invalid value for '{flag}': '{value}' is not '{choice}'."
        ));
    }
    let choices = choices
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>()
        .join(", ");
    usage(&format!(
        "Invalid value for '{flag}': '{value}' is not one of {choices}."
    ))
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Usage: gobby tasks list [OPTIONS]\nTry 'gobby tasks list --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    stdout(
        concat!(
            "Usage: gobby tasks list [OPTIONS]\n\n  List tasks.\n\nOptions:\n",
            "  --state [blocked|closed|deferred|escalated|in_progress|needs_human|open]\n",
            "                                  Filter by canonical task state\n",
            "  --active                        Show all non-closed work\n",
            "  -p, --project TEXT              Filter by project (name or UUID)\n",
            "  --claimed                       Show only claimed tasks\n",
            "  --unclaimed                     Show only unclaimed tasks\n",
            "  --ready                         Show only ready tasks with no unresolved\n",
            "                                  blocking dependencies\n",
            "  --blocked                       Show only canonically blocked tasks\n",
            "  --closed                        Show only canonically closed tasks\n",
            "  --escalated                     Show only canonically escalated tasks\n",
            "  -l, --limit INTEGER             Max tasks to show\n",
            "  --group [project]               Group output by project. When omitted, tasks\n",
            "                                  are auto-grouped by project if no project\n",
            "                                  context is detected.\n",
            "  --json                          Output as JSON\n",
            "  --help                          Show this message and exit.\n",
        )
        .to_owned(),
    )
}

async fn list(
    options: Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
    terminal: Option<Terminal>,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, options.project).await?;
    let claimed = (options.claimed || options.unclaimed).then_some(options.claimed);
    let closed = (options.active || options.closed || options.escalated).then_some(options.closed);
    let queue = if options.ready {
        Some("ready")
    } else {
        options.blocked.then_some("blocked")
    };
    let filtered =
        options.state.is_some() || queue.is_some() || closed.is_some() || claimed.is_some();
    let request = json!({
        "state": options.state,
        "queue": queue,
        "claimed": claimed,
        "closed": closed,
        "escalated": options.escalated.then_some(true),
        "limit": options.limit,
        "all_projects": project.is_none(),
        "include_ancestors": filtered && !options.json,
        "display": !options.json,
    });
    let reply = client
        .request(
            Method::POST,
            LIST_PATH,
            &[],
            project.as_deref(),
            Some(&request),
        )
        .await?
        .into_json()?;
    let listing: Listing = serde_json::from_value(reply)
        .map_err(|_| CommandError::connection("invalid task list response"))?;
    if options.json {
        return OperatorOutput::json(&Value::Array(listing.rows));
    }
    if listing.rows.is_empty() {
        let description = queue.map_or(String::new(), |queue| format!("{queue} "));
        return Ok(stdout(format!("No {description}tasks found.\n")));
    }
    let label = options.state.or(queue).or_else(|| {
        if options.closed {
            Some("closed")
        } else if options.escalated {
            Some("escalated")
        } else if options.claimed {
            Some("claimed")
        } else if options.unclaimed {
            Some("unclaimed")
        } else {
            options.active.then_some("active")
        }
    });
    let label = label.map_or(String::new(), |label| format!("{label} "));
    let body = render::rows(
        &listing,
        options.group || project.is_none(),
        terminal.unwrap_or_else(Terminal::current),
    );
    Ok(stdout(format!(
        "Found {} {label}tasks:\n{body}",
        listing.rows.len()
    )))
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
