//! Dormant `tasks search`: keyword search over tasks (`cli/tasks/search.py`), read from
//! the native `search_tasks` tool. `--json` reads each hit's full record through
//! `get_task`, which is `Task.to_dict()` followed by detail keys this verb removes.

use std::path::Path;

use reqwest::Method;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::listing::{click_error, split_option};
use super::{escape_terminal_text, get_task, OperatorClient, OperatorOutput, TaskLookup};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const SEARCH_TOOL: &[&str] = &["api", "mcp", "gobby-tasks", "tools", "search_tasks"];
/// Keys the full `get_task` record appends after `Task.to_dict()`.
const DETAIL_KEYS: [&str; 4] = [
    "dependencies",
    "candidate_sent_at",
    "receipts",
    "attestations",
];

struct Options<'a> {
    query: Option<&'a str>,
    task_type: Option<&'a str>,
    priority: Option<i64>,
    project: Option<&'a str>,
    all_projects: bool,
    limit: i64,
    min_score: f64,
    json: bool,
}

/// One search hit, checked before anything is printed or read.
struct Hit {
    id: Uuid,
    reference: String,
    score: Value,
    state: String,
    priority: String,
    title: String,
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
    search(options, cwd, client)
        .await
        .unwrap_or_else(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            OperatorOutput::from_error(error)
        })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut options = Options {
        query: None,
        task_type: None,
        priority: None,
        project: None,
        all_projects: false,
        limit: 20,
        min_score: 0.0,
        json: false,
    };
    // Click converts values after parsing, in the order they appeared.
    let mut conversions: Vec<(&str, &str)> = Vec::new();
    let mut arguments = arguments.iter().map(String::as_str);
    let mut only_positionals = false;
    let mut values: Vec<&str> = Vec::new();
    while let Some(argument) = arguments.next() {
        if only_positionals || argument == "-" || !argument.starts_with('-') {
            values.push(argument);
            continue;
        }
        if argument == "--" {
            only_positionals = true;
            continue;
        }
        if !argument.starts_with("--") {
            // Click walks a short cluster one letter at a time (click/parser.py
            // _match_short_opt): a flag letter is set and the walk goes on; a valued letter
            // takes the rest of the word, else the next argument, and ends the walk.
            for (at, letter) in argument.char_indices().skip(1) {
                let flag = match letter {
                    'a' => {
                        options.all_projects = true;
                        continue;
                    }
                    't' => "-t",
                    'p' => "-p",
                    'n' => "-n",
                    _ => return Err(usage(&no_such_option(&format!("-{letter}"), &[]))),
                };
                let rest = &argument[at + letter.len_utf8()..];
                let value = Some(rest)
                    .filter(|rest| !rest.is_empty())
                    .or_else(|| arguments.next())
                    .ok_or_else(|| {
                        click_error(&format!("Option '{flag}' requires an argument."))
                    })?;
                match flag {
                    "-t" => options.task_type = Some(value),
                    _ => conversions.push((flag, value)),
                }
                break;
            }
            continue;
        }
        let (flag, attached) = split_option(argument);
        let mut value = || {
            attached
                .or_else(|| arguments.next())
                .ok_or_else(|| click_error(&format!("Option '{flag}' requires an argument.")))
        };
        match flag {
            "--type" => options.task_type = Some(value()?),
            "--project" => options.project = Some(value()?),
            "--priority" | "--limit" | "--min-score" => {
                conversions.push((flag, value()?));
            }
            "--all-projects" | "--json" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--all-projects" => options.all_projects = true,
            "--json" => options.json = true,
            "--help" => return Err(help()),
            _ => {
                let long_options = &[
                    "--all-projects",
                    "--help",
                    "--json",
                    "--limit",
                    "--min-score",
                    "--priority",
                    "--project",
                    "--type",
                ];
                return Err(usage(&no_such_option(flag, long_options)));
            }
        }
    }
    let mut values = values.into_iter();
    options.query = values.next();
    let extra = values.next();
    if options.query.is_none() {
        return Err(usage("Missing argument 'QUERY'."));
    }
    for (flag, value) in conversions {
        match flag {
            "--priority" | "-p" => {
                options.priority = Some(integer("'--priority' / '-p'", value)?);
            }
            "--limit" | "-n" => options.limit = integer("'--limit' / '-n'", value)?,
            _ => {
                options.min_score = value.trim().parse().map_err(|_| {
                    usage(&format!(
                        "Invalid value for '--min-score': '{value}' is not a valid float."
                    ))
                })?;
            }
        }
    }
    if let Some(extra) = extra {
        return Err(usage(&format!("Got unexpected extra argument ({extra})")));
    }
    Ok(options)
}

fn integer(names: &str, value: &str) -> Result<i64, OperatorOutput> {
    value.trim().parse().map_err(|_| {
        usage(&format!(
            "Invalid value for {names}: '{value}' is not a valid integer."
        ))
    })
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks search [OPTIONS] QUERY\nTry 'gobby tasks search --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    OperatorOutput {
        stdout: concat!(
            "Usage: gobby tasks search [OPTIONS] QUERY\n\n",
            "  Search tasks using keyword search.\n\n",
            "  QUERY is the natural language search query.\n\n",
            "  Examples:\n\n",
            "      gobby tasks search \"authentication\"\n\n",
            "      gobby tasks search \"refactor\" --type bug --limit 10\n\n",
            "Options:\n",
            "  -t, --type TEXT         Filter by task type (task, bug, feature, epic)\n",
            "  -p, --priority INTEGER  Filter by priority (1=High, 2=Medium, 3=Low)\n",
            "  --project TEXT          Filter by project (name or UUID). Default: current\n",
            "                          project.\n",
            "  -a, --all-projects      Search all projects instead of just the current\n",
            "                          project\n",
            "  -n, --limit INTEGER     Maximum number of results (default: 20)\n",
            "  --min-score FLOAT       Minimum similarity score threshold (0.0-1.0)\n",
            "  --json                  Output as JSON\n",
            "  --help                  Show this message and exit.\n",
        )
        .to_owned(),
        ..OperatorOutput::default()
    }
}

async fn search(
    options: Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let typed = options.query.unwrap_or_default();
    let query = typed.trim();
    if query.is_empty() {
        return Ok(OperatorOutput {
            stderr: "Error: Query cannot be empty.\n".to_owned(),
            ..OperatorOutput::default()
        });
    }
    // Python searches every project with -a, or when no project resolves.
    let project = if options.all_projects {
        None
    } else {
        client.resolve_project(cwd, options.project).await?
    };
    let mut arguments = Map::new();
    arguments.insert("query".into(), json!(query));
    if let Some(task_type) = options.task_type {
        arguments.insert("task_type".into(), json!(task_type));
    }
    if let Some(priority) = options.priority {
        arguments.insert("priority".into(), json!(priority));
    }
    arguments.insert("limit".into(), json!(options.limit));
    arguments.insert("min_score".into(), json!(options.min_score));
    match &project {
        Some(project) => arguments.insert("project".into(), json!(project)),
        None => arguments.insert("all_projects".into(), json!(true)),
    };
    let mut reply = client
        .request(
            Method::POST,
            SEARCH_TOOL,
            &[],
            project.as_deref(),
            Some(&Value::Object(arguments)),
        )
        .await?
        .into_json()?;
    let result = reply["result"].take();
    if reply["success"] != true {
        return Err(failure(&reply, "task search failed"));
    }
    if result.get("error").is_some() {
        return Err(failure(&result, "task search failed"));
    }
    let hits = result["tasks"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(Hit::read)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    // The tool obeys -n, so a longer reply is malformed; this bounds the record reads.
    if hits.len() > usize::try_from(options.limit).unwrap_or(0) {
        return Err(invalid());
    }
    if options.json {
        let mut tasks = Vec::with_capacity(hits.len());
        for hit in &hits {
            let id = hit.id.to_string();
            let mut record = match get_task(client, project.as_deref(), &id, false).await? {
                TaskLookup::Found(record) => record,
                // Deleted since the search: Python reads both at once, so skip it.
                TaskLookup::Missing(_) => continue,
            };
            let fields = record
                .as_object_mut()
                .filter(|fields| fields.get("id") == Some(&json!(id)))
                .ok_or_else(|| CommandError::connection("invalid task record response"))?;
            for key in DETAIL_KEYS {
                fields.shift_remove(key);
            }
            fields.insert("score".into(), hit.score.clone());
            tasks.push(record);
        }
        return OperatorOutput::json(&json!({
            "query": query,
            "count": tasks.len(),
            "tasks": tasks,
        }));
    }
    let typed = escape_terminal_text(typed);
    if hits.is_empty() {
        return Ok(stdout(format!("No tasks found matching '{typed}'.\n")));
    }
    let mut text = format!(
        "Found {} task(s) matching '{typed}':\n\n{:<6} {:<7} {:<12} {:<4} Title\n{}\n",
        hits.len(),
        "#",
        "Score",
        "State",
        "Pri",
        "-".repeat(70),
    );
    for hit in &hits {
        let score = hit.score.as_f64().unwrap_or_default();
        text.push_str(&format!(
            "{:<6} {score:<7.3} {:<12} {:<4} {}\n",
            hit.reference, hit.state, hit.priority, hit.title,
        ));
    }
    Ok(stdout(text))
}

impl Hit {
    /// Read a native search hit; `None` when any field has the wrong type.
    fn read(hit: &Value) -> Option<Self> {
        let id = Uuid::parse_str(hit["id"].as_str()?).ok()?;
        let score = hit.get("score").filter(|score| score.is_number())?.clone();
        let reference = match &hit["seq_num"] {
            Value::Null => id.to_string()[..8].to_owned(),
            sequence => match sequence.as_i64()? {
                0 => id.to_string()[..8].to_owned(),
                sequence => format!("#{sequence}"),
            },
        };
        let state = hit["state"]["name"].as_str()?;
        let priority = match &hit["priority"] {
            Value::Null => String::new(),
            priority => match priority.as_i64()? {
                0 => String::new(),
                priority => priority.to_string(),
            },
        };
        let title = match &hit["title"] {
            Value::Null => "",
            title => title.as_str()?,
        };
        Some(Self {
            id,
            reference,
            score,
            state: escape_terminal_text(&state.chars().take(11).collect::<String>()).into_owned(),
            priority,
            title: escape_terminal_text(&title.chars().take(45).collect::<String>()).into_owned(),
        })
    }
}

fn failure(body: &Value, fallback: &str) -> CommandError {
    CommandError {
        code: 1,
        message: body["error"].as_str().unwrap_or(fallback).to_owned(),
    }
}

fn invalid() -> CommandError {
    CommandError::connection("invalid task search response")
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
