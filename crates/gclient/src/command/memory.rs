//! Dormant operator commands for memories.

use std::collections::BTreeMap;
use std::path::Path;

use reqwest::Method;
use serde::Deserialize;

use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::option_suggestion::no_such_option;
use super::CommandError;

mod backup;
mod dream;
mod graph_counts;
mod local_backup;
mod maintenance;
mod records;
mod restore;

const GROUP_USAGE: &str = "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...";
const STATS_USAGE: &str = "Usage: gobby memory stats [OPTIONS]";

const GROUP_HELP: &str = concat!(
    "Usage: gobby memory [OPTIONS] COMMAND [ARGS]...\n",
    "\n",
    "  Manage Gobby memories.\n",
    "\n",
    "Options:\n",
    "  --help  Show this message and exit.\n",
    "\n",
    "Commands:\n",
    "  backfill-unscoped-lessons  Stamp scope:unscoped on confirmed review...\n",
    "  backup                     Backup memories to JSONL file.\n",
    "  clear-graph                Clear only the FalkorDB knowledge graph...\n",
    "  create                     Create a new memory.\n",
    "  dedupe                     Remove duplicate memories (same content,...\n",
    "  delete                     Delete a memory by ID (UUID or prefix).\n",
    "  dream                      Start a memory dream sweep and watch it to a...\n",
    "  export                     Export memories as markdown.\n",
    "  graph-counts               Show actual FalkorDB knowledge graph counts.\n",
    "  invalidate                 Wipe and rebuild ALL memory indices...\n",
    "  list                       List all memories with optional filtering.\n",
    "  rebuild-crossrefs          Rebuild cross-references between memories...\n",
    "  rebuild-graph              Extract entities from memories into the...\n",
    "  recall                     Retrieve memories with optional tag filtering.\n",
    "  reconcile                  Reconcile Qdrant and FalkorDB with the...\n",
    "  reindex-embeddings         Regenerate embeddings for all memories.\n",
    "  restore                    Restore memories from a JSONL backup file.\n",
    "  show                       Show details of a specific memory (UUID or...\n",
    "  stats                      Show memory system statistics.\n",
    "  update                     Update an existing memory (UUID or prefix).\n",
);

const STATS_HELP: &str = concat!(
    "Usage: gobby memory stats [OPTIONS]\n",
    "\n",
    "  Show memory system statistics.\n",
    "\n",
    "Options:\n",
    "  -p, --project TEXT  Project (name or UUID)\n",
    "  --help              Show this message and exit.\n",
);

/// Run the dormant memory group. Arguments begin after the group name.
pub(super) async fn run_operator(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    if let Some(arguments) = backup::arguments(arguments) {
        return backup::run(arguments, context).await;
    }
    if let Some((_, rest)) = arguments
        .split_first()
        .filter(|(command, _)| command.as_str() == "restore")
    {
        return restore::run(rest, context).await;
    }
    match context.client() {
        Ok(client) => run(arguments, &context.cwd, &client).await,
        Err(error) => OperatorOutput::from_error(error),
    }
}

pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    execute(arguments, cwd, client)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn execute(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let mut args = arguments.iter().map(String::as_str).peekable();
    let mut help = false;
    while args.peek().is_some_and(|arg| is_option(arg)) {
        match args.next() {
            Some("--") | None => break,
            Some("--help") => help = true,
            Some(option) => {
                return Err(option_error(
                    option,
                    &["--help"],
                    GROUP_USAGE,
                    "gobby memory",
                ))
            }
        }
    }
    if help {
        return Ok(stdout(GROUP_HELP.into()));
    }

    match args.next() {
        Some("dream") => {
            let tail = &arguments[arguments.len() - args.len()..];
            Ok(dream::run(tail, client).await)
        }
        Some("graph-counts") => graph_counts::run(args, cwd, client).await,
        Some(
            command @ ("clear-graph" | "invalidate" | "rebuild-graph" | "rebuild-crossrefs"
            | "reconcile" | "reindex-embeddings"),
        ) => {
            let tail = &arguments[arguments.len() - args.len()..];
            Ok(maintenance::run(command, tail, cwd, client).await)
        }
        Some(command @ ("list" | "show")) => {
            let tail = &arguments[arguments.len() - args.len()..];
            Ok(records::run(command, tail, cwd, client).await)
        }
        Some("stats") => match parse_read(args, STATS_USAGE, "gobby memory stats", false)? {
            ReadCommand::Help => Ok(stdout(STATS_HELP.into())),
            ReadCommand::Read { project, .. } => stats(client, cwd, project).await,
        },
        Some(command) => Err(usage_error(
            GROUP_USAGE,
            "gobby memory",
            &format!("No such command '{command}'."),
        )),
        None if arguments.is_empty() => Ok(OperatorOutput {
            exit: 2,
            stderr: GROUP_HELP.into(),
            ..OperatorOutput::default()
        }),
        None => Err(usage_error(GROUP_USAGE, "gobby memory", "Missing command.")),
    }
}

enum ReadCommand<'a> {
    Help,
    Read {
        project: Option<&'a str>,
        json: bool,
    },
}

fn parse_read<'a>(
    mut args: impl Iterator<Item = &'a str>,
    usage: &str,
    command: &str,
    allow_json: bool,
) -> Result<ReadCommand<'a>, CommandError> {
    let mut help = false;
    let mut project = None;
    let mut json = false;
    let mut extras = Vec::new();
    while let Some(arg) = args.next() {
        match arg {
            "--" => {
                extras.extend(args);
                break;
            }
            "--help" => help = true,
            "--json" if allow_json => json = true,
            _ if allow_json && arg.starts_with("--json=") => {
                return Err(CommandError::usage(
                    "Error: Option '--json' does not take a value.",
                ));
            }
            "-p" | "--project" => {
                project = Some(args.next().ok_or_else(|| {
                    CommandError::usage(format!("Error: Option '{arg}' requires an argument."))
                })?);
            }
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--project=")
                    .or_else(|| arg.strip_prefix("-p"))
                {
                    project = Some(value);
                } else if is_option(arg) {
                    let long_options: &[&str] = if allow_json {
                        &["--help", "--json", "--project"]
                    } else {
                        &["--help", "--project"]
                    };
                    return Err(option_error(arg, long_options, usage, command));
                } else {
                    extras.push(arg);
                }
            }
        }
    }
    if help {
        Ok(ReadCommand::Help)
    } else if extras.is_empty() {
        if project == Some("") {
            return Err(CommandError::usage("Error: Project reference is empty."));
        }
        Ok(ReadCommand::Read { project, json })
    } else {
        let plural = if extras.len() == 1 { "" } else { "s" };
        Err(usage_error(
            usage,
            command,
            &format!(
                "Got unexpected extra argument{plural} ({})",
                extras.join(" ")
            ),
        ))
    }
}

fn is_option(value: &str) -> bool {
    value.starts_with('-') && value != "-"
}

fn option_error(option: &str, long_options: &[&str], usage: &str, command: &str) -> CommandError {
    if option.starts_with("--help=") {
        return CommandError::usage("Error: Option '--help' does not take a value.");
    }
    let option = if option.starts_with("--") {
        option.split('=').next().unwrap_or(option)
    } else {
        let end = option
            .char_indices()
            .nth(2)
            .map_or(option.len(), |(index, _)| index);
        &option[..end]
    };
    usage_error(usage, command, &no_such_option(option, long_options))
}

fn usage_error(usage: &str, command: &str, message: &str) -> CommandError {
    let message = escape_terminal_text(message);
    CommandError::usage(format!(
        "{usage}\nTry '{command} --help' for help.\n\nError: {message}"
    ))
}

#[derive(Deserialize)]
struct MemoryStats {
    total_count: u64,
    by_type: BTreeMap<String, u64>,
}

async fn resolve_project(
    client: &OperatorClient,
    cwd: &Path,
    project: Option<&str>,
) -> Result<Option<String>, CommandError> {
    let Some(reference) = project else {
        return Ok(None);
    };
    client
        .resolve_project(cwd, Some(reference))
        .await
        .map_err(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            error
        })?
        .map(Some)
        .ok_or_else(|| CommandError::usage("Error: Project reference did not resolve."))
}

async fn stats(
    client: &OperatorClient,
    cwd: &Path,
    project: Option<&str>,
) -> Result<OperatorOutput, CommandError> {
    let project = resolve_project(client, cwd, project).await?;
    let query = project.as_deref().map(|id| [("project_id", id)]);
    let reply = client
        .request(
            Method::GET,
            &["api", "memories", "stats"],
            query.as_ref().map_or(&[], |pairs| pairs.as_slice()),
            project.as_deref(),
            None,
        )
        .await?
        .into_json()?;
    let stats: MemoryStats = serde_json::from_value(reply)
        .map_err(|_| CommandError::connection("invalid memory statistics response"))?;
    let mut output = format!(
        "Memory Statistics:\n  Total Memories: {}\n",
        stats.total_count
    );
    if !stats.by_type.is_empty() {
        output.push_str("  By Type:\n");
        // The public response does not preserve Python's first-seen memory order.
        for (memory_type, count) in stats.by_type {
            let memory_type = escape_terminal_text(&memory_type);
            output.push_str(&format!("    {memory_type}: {count}\n"));
        }
    }
    Ok(stdout(output))
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

#[cfg(test)]
mod tests;
