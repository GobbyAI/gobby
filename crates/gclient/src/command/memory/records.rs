use std::fmt::Write;
use std::path::Path;

use chrono::DateTime;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{resolve_project, stdout, CommandError, OperatorClient, OperatorOutput};
use crate::command::click::{Arguments, Click, ValueOption};
use crate::command::operator::{escape_terminal_multiline, escape_terminal_text, status_error};
use crate::command::rollback::python_repr;

const LIST: Click<'static> = Click {
    command: "memory list",
    usage: "Usage: gobby memory list [OPTIONS]\n",
};
const SHOW: Click<'static> = Click {
    command: "memory show",
    usage: "Usage: gobby memory show [OPTIONS] MEMORY_REF\n",
};
const PROJECT: ValueOption = ValueOption {
    long: "--project",
    short: Some("-p"),
};
const LIST_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--type",
        short: Some("-t"),
    },
    ValueOption {
        long: "--limit",
        short: Some("-n"),
    },
    PROJECT,
    ValueOption {
        long: "--tags-all",
        short: None,
    },
    ValueOption {
        long: "--tags-any",
        short: None,
    },
    ValueOption {
        long: "--tags-none",
        short: None,
    },
];
const LIST_HELP: &str = concat!(
    "\n  List all memories with optional filtering.\n\nOptions:\n",
    "  -t, --type [fact|preference|pattern|context]\n",
    "                                  Filter by type\n",
    "  -n, --limit INTEGER             Max results\n",
    "  -p, --project TEXT              Project (name or UUID)\n",
    "  --tags-all TEXT                 Require ALL tags (comma-separated)\n",
    "  --tags-any TEXT                 Require ANY tag (comma-separated)\n",
    "  --tags-none TEXT                Exclude memories with these tags (comma-separated)\n",
    "  --help                          Show this message and exit.\n",
);
const SHOW_HELP: &str = concat!(
    "\n  Show details of a specific memory (UUID or prefix).\n\nOptions:\n",
    "  -p, --project TEXT  Project (name or UUID)\n",
    "  --help              Show this message and exit.\n",
);
const MEMORY_TYPES: &[&str] = &["fact", "preference", "pattern", "context"];

#[derive(Deserialize)]
struct Page {
    memories: Vec<Summary>,
}

#[derive(Deserialize)]
struct Summary {
    id: String,
    memory_type: String,
    tags: Vec<String>,
    content: String,
}

#[derive(Deserialize)]
struct Record {
    #[serde(flatten)]
    summary: Summary,
    created_at: String,
    updated_at: String,
    source_type: String,
    access_count: i64,
    surfaced_count: i64,
}

pub(super) async fn run(
    command: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    parse_and_run(command, arguments, cwd, client)
        .await
        .unwrap_or_else(|output| output)
}

async fn parse_and_run(
    command: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let is_list = command == "list";
    let (click, options, positionals, help) = if is_list {
        (LIST, LIST_OPTIONS, &[][..], LIST_HELP)
    } else {
        (SHOW, &[PROJECT][..], &["MEMORY_REF"][..], SHOW_HELP)
    };
    let args = click.parse_options(arguments, &[], options, true)?;
    if args.has("--help") {
        return Ok(click.help(help));
    }
    click.exact_positions(&args.positions, positionals)?;
    if is_list {
        let limit = args.value("--limit").unwrap_or("50");
        let limit = limit.trim().parse::<i64>().map_err(|_| {
            click.usage_error(&format!(
                "Invalid value for '--limit' / '-n': {} is not a valid integer.",
                python_repr(limit)
            ))
        })?;
        let memory_type = args.value("--type");
        if let Some(value) = memory_type.filter(|value| !MEMORY_TYPES.contains(value)) {
            return Err(click.usage_error(&format!(
                "Invalid value for '--type' / '-t': {} is not one of 'fact', 'preference', 'pattern', 'context'.",
                python_repr(value)
            )));
        }
        list(client, cwd, &args, limit, memory_type).await
    } else {
        show(client, cwd, args.value("--project"), args.positions[0]).await
    }
    .map_err(OperatorOutput::from_error)
}

async fn list(
    client: &OperatorClient,
    cwd: &Path,
    args: &Arguments<'_>,
    limit: i64,
    memory_type: Option<&str>,
) -> Result<OperatorOutput, CommandError> {
    let project = resolve_project(
        client,
        cwd,
        args.value("--project").filter(|value| !value.is_empty()),
    )
    .await?;
    let limit = limit.to_string();
    let mut query = vec![("limit", limit.as_str())];
    query.extend(project.as_deref().map(|id| ("project_id", id)));
    query.extend(memory_type.map(|kind| ("memory_type", kind)));
    for (option, key) in [
        ("--tags-all", "tags_all"),
        ("--tags-any", "tags_any"),
        ("--tags-none", "tags_none"),
    ] {
        query.extend(args.value(option).map(|value| (key, value)));
    }
    let body = request(
        client,
        &["api", "memories"],
        &query,
        project.as_deref(),
        None,
    )
    .await?;
    let page: Page = serde_json::from_value(body)
        .map_err(|_| CommandError::connection("invalid memory list response"))?;
    if page.memories.is_empty() {
        return Ok(stdout("No memories found.\n".into()));
    }
    let mut out = String::new();
    for summary in page.memories {
        let id: String = summary.id.chars().take(8).collect();
        let kind = escape_terminal_text(&summary.memory_type);
        let _ = write!(out, "[{}] ({kind})", escape_terminal_text(&id));
        if !summary.tags.is_empty() {
            let _ = write!(out, " [{}]", escape_terminal_text(&summary.tags.join(", ")));
        }
        let content_end = summary.content.char_indices().nth(100).map(|(end, _)| end);
        let content = content_end.map_or(summary.content.as_str(), |end| &summary.content[..end]);
        let ellipsis = if content_end.is_some() { "..." } else { "" };
        let _ = writeln!(out, "\n  {}{ellipsis}", escape_terminal_multiline(content));
    }
    Ok(stdout(out))
}

async fn show(
    client: &OperatorClient,
    cwd: &Path,
    project: Option<&str>,
    reference: &str,
) -> Result<OperatorOutput, CommandError> {
    let project = resolve_project(client, cwd, project.filter(|value| !value.is_empty())).await?;
    let query = project.as_deref().map(|id| [("project_id", id)]);
    let body = request(
        client,
        &["api", "memories", reference],
        query.as_ref().map_or(&[], |pairs| pairs.as_slice()),
        project.as_deref(),
        Some(reference),
    )
    .await?;
    let record: Record = serde_json::from_value(body)
        .map_err(|_| CommandError::connection("invalid memory record response"))?;
    let Summary {
        id,
        memory_type,
        tags,
        content,
    } = record.summary;
    let created = display_timestamp(&record.created_at);
    let updated = display_timestamp(&record.updated_at);
    let mut out = format!(
        "ID: {}\nType: {}\nCreated: {created}\nUpdated: {updated}\nSource: {}\nAccess Count: {}\nSurfaced: {}\n",
        escape_terminal_text(&id),
        escape_terminal_text(&memory_type),
        escape_terminal_text(&record.source_type),
        record.access_count,
        record.surfaced_count,
    );
    if !tags.is_empty() {
        let _ = writeln!(out, "Tags: {}", escape_terminal_text(&tags.join(", ")));
    }
    let _ = writeln!(out, "Content:\n{}", escape_terminal_multiline(&content));
    Ok(stdout(out))
}

fn display_timestamp(raw: &str) -> String {
    let Ok(timestamp) = DateTime::parse_from_rfc3339(raw) else {
        return escape_terminal_text(raw).into_owned();
    };
    let seconds = timestamp.format("%Y-%m-%d %H:%M:%S");
    let offset = timestamp.format("%:z");
    let micros = timestamp.timestamp_subsec_micros();
    if micros == 0 {
        format!("{seconds}{offset}")
    } else {
        format!("{seconds}.{micros:06}{offset}")
    }
}

async fn request(
    client: &OperatorClient,
    path: &[&str],
    query: &[(&str, &str)],
    project: Option<&str>,
    reference: Option<&str>,
) -> Result<Value, CommandError> {
    let reply = client
        .request(Method::GET, path, query, project, None)
        .await?;
    let message = match (reply.status, reference) {
        (StatusCode::NOT_FOUND, Some(reference)) => {
            format!(
                "Error: Memory not found: {}",
                escape_terminal_text(reference)
            )
        }
        (StatusCode::CONFLICT, Some(reference)) => {
            let reference = escape_terminal_text(reference);
            let mut message = String::new();
            if let Some(candidates) = reply
                .body
                .as_ref()
                .and_then(|body| body["candidates"].as_array())
            {
                let _ = writeln!(message, "Ambiguous memory reference '{reference}' matches:");
                for id in candidates
                    .iter()
                    .take(5)
                    .filter_map(Value::as_str)
                    .filter_map(|id| Uuid::parse_str(id).ok())
                {
                    let _ = writeln!(message, "  {id}");
                }
            }
            let _ = write!(message, "Error: Ambiguous memory reference: {reference}");
            message
        }
        (status, _) if status.is_server_error() => format!("Error: {}", status_error(status)),
        _ => return reply.into_json(),
    };
    Err(CommandError { code: 1, message })
}
