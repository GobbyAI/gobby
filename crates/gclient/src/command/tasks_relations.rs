use std::fmt::Write;
use std::path::Path;

use reqwest::Method;
use serde_json::{json, Value};

use crate::command::click::{Click, ValueOption};

use super::{
    escape_terminal_text, flag, required_text, resolve_task, resolve_task_record, server_error,
    text, CommandError, OperatorClient, OperatorOutput, Resolution,
};

const DEP: Click<'static> = Click {
    command: "tasks dep",
    usage: "Usage: gobby tasks dep [OPTIONS] COMMAND [ARGS]...\n",
};
const ADD: Click<'static> = Click {
    command: "tasks dep add",
    usage: "Usage: gobby tasks dep add [OPTIONS] TASK BLOCKER\n",
};
const REMOVE: Click<'static> = Click {
    command: "tasks dep remove",
    usage: "Usage: gobby tasks dep remove [OPTIONS] TASK BLOCKER\n",
};
const COMMIT: Click<'static> = Click {
    command: "tasks commit",
    usage: "Usage: gobby tasks commit [OPTIONS] COMMAND [ARGS]...\n",
};
const TREE: Click<'static> = Click {
    command: "tasks dep tree",
    usage: "Usage: gobby tasks dep tree [OPTIONS] TASK\n",
};
const CYCLES: Click<'static> = Click {
    command: "tasks dep cycles",
    usage: "Usage: gobby tasks dep cycles [OPTIONS]\n",
};
const LIST: Click<'static> = Click {
    command: "tasks commit list",
    usage: "Usage: gobby tasks commit list [OPTIONS] TASK\n",
};

const DEP_HELP: &str = "
  Manage task dependencies.

Options:
  --help  Show this message and exit.

Commands:
  add     Add a dependency: BLOCKER blocks TASK.
  cycles  Check for dependency cycles.
  remove  Remove a dependency between tasks.
  tree    Show dependency tree for a task.
";
const DEPENDENCY_TYPES: &[&str] = &["blocks", "related", "discovered-from"];

fn add_help() -> String {
    let types = DEPENDENCY_TYPES.join(", ");
    format!(
        "
  Add a dependency: BLOCKER blocks TASK.

  TASK/BLOCKER can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.

  Example: gobby tasks dep add #3 #1 means #1 blocks #3 (task #3 depends on
  task #1)

Options:
  -t, --type TEXT  Dependency type ({types})
  --help           Show this message and exit.
"
    )
}
const REMOVE_HELP: &str = "
  Remove a dependency between tasks.

  TASK/BLOCKER can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.

Options:
  --help  Show this message and exit.
";
const DEP_TYPE: &[ValueOption] = &[ValueOption {
    long: "--type",
    short: Some("-t"),
}];

const COMMIT_HELP: &str = "
  Manage commit links for tasks.

Options:
  --help  Show this message and exit.

Commands:
  auto    Auto-link commits that mention task IDs.
  link    Link a commit to a task.
  list    List commits linked to a task.
  unlink  Unlink a commit from a task.
";
const TREE_HELP: &str = "
  Show dependency tree for a task.

  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.

Options:
  --help  Show this message and exit.
";
const CYCLES_HELP: &str = "
  Check for dependency cycles.

Options:
  --help  Show this message and exit.
";
const LIST_HELP: &str = "
  List commits linked to a task.

  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.

Options:
  --help  Show this message and exit.
";

pub(super) async fn dep(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let (verb, rest) = match DEP.subcommand(arguments, DEP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let result = match verb {
        "tree" => match task_argument(&TREE, rest, TREE_HELP) {
            Ok(reference) => tree(reference, cwd, client).await,
            Err(output) => return output,
        },
        "cycles" => {
            let parsed = match CYCLES.parse(rest, &[], &[]) {
                Ok(parsed) => parsed,
                Err(output) => return output,
            };
            if parsed.has("--help") {
                return CYCLES.help(CYCLES_HELP);
            }
            if let Err(output) = CYCLES.exact_positions(&parsed.positions, &[]) {
                return output;
            }
            cycles(client).await
        }
        "add" => change_dependency(rest, cwd, client, true).await,
        "remove" => change_dependency(rest, cwd, client, false).await,
        _ => return DEP.unknown_command(verb),
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn change_dependency(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
    add: bool,
) -> Result<OperatorOutput, CommandError> {
    let (click, options) = if add {
        (&ADD, DEP_TYPE)
    } else {
        (&REMOVE, &[][..])
    };
    let parsed = match click.parse(arguments, &[], options) {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(if add {
            click.help(&add_help())
        } else {
            click.help(REMOVE_HELP)
        });
    }
    if let Err(output) = click.exact_positions(&parsed.positions, &["TASK", "BLOCKER"]) {
        return Ok(output);
    }

    let (task, project) = match resolve_task(parsed.positions[0].trim(), cwd, client).await? {
        Resolution::Found { task, project } => (task, project),
        Resolution::Unresolved(output) => return Ok(output),
    };
    let blocker = match resolve_task(parsed.positions[1].trim(), cwd, client).await? {
        Resolution::Found { task, .. } => task,
        Resolution::Unresolved(output) => return Ok(output),
    };
    let task_id = required_text(&task, "id")?;
    let blocker_id = required_text(&blocker, "id")?;
    if add && task_id == blocker_id {
        return Ok(OperatorOutput {
            stderr: "Error: Task cannot depend on itself\n".into(),
            ..OperatorOutput::default()
        });
    }
    let (task_short, blocker_short) = (short_id(task_id), short_id(blocker_id));
    let (tool, arguments, outcome, stdout) = if add {
        let dep_type = parsed.value("--type").unwrap_or("blocks");
        if !DEPENDENCY_TYPES.contains(&dep_type) {
            return Err(CommandError {
                code: 1,
                message: format!(
                    "Invalid dependency type: {}. Valid types: {}",
                    escape_terminal_text(dep_type),
                    DEPENDENCY_TYPES.join(", "),
                ),
            });
        }
        (
            "add_dependency",
            json!({"task_id": task_id, "depends_on": blocker_id, "dep_type": dep_type}),
            "added",
            format!("Added dependency: {blocker_short} {dep_type} {task_short}\n"),
        )
    } else {
        (
            "remove_dependency",
            json!({"task_id": task_id, "depends_on": blocker_id}),
            "removed",
            format!("Removed dependency between {task_short} and {blocker_short}\n"),
        )
    };
    let mut body = dependency_request(client, project.as_deref(), tool, &arguments).await?;
    if dependency_result(&mut body)?[outcome] != true {
        return Err(CommandError::connection("invalid task dependency response"));
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

pub(super) async fn commit(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let (verb, rest) = match COMMIT.subcommand(arguments, COMMIT_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    match verb {
        "list" => match task_argument(&LIST, rest, LIST_HELP) {
            Ok(reference) => commits(reference, cwd, client)
                .await
                .unwrap_or_else(OperatorOutput::from_error),
            Err(output) => output,
        },
        "auto" | "link" | "unlink" => {
            COMMIT.usage_error(&format!("Command '{verb}' is not available in gclient."))
        }
        _ => COMMIT.unknown_command(verb),
    }
}

fn task_argument<'a>(
    command: &Click<'_>,
    arguments: &'a [String],
    help: &str,
) -> Result<&'a str, OperatorOutput> {
    let parsed = command.parse(arguments, &[], &[])?;
    if parsed.has("--help") {
        return Err(command.help(help));
    }
    command.exact_positions(&parsed.positions, &["TASK"])?;
    Ok(parsed.positions[0])
}

async fn tree(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (task, project) = match resolve_task(reference.trim(), cwd, client).await? {
        Resolution::Found { task, project } => (task, project),
        Resolution::Unresolved(output) => return Ok(output),
    };
    let id = required_text(&task, "id")?;
    let title = escape_terminal_text(required_text(&task, "title")?);
    let tree = dependency_read(
        client,
        project.as_deref(),
        "get_dependency_tree",
        &json!({"task_id": id}),
    )
    .await?;
    let mut stdout = format!("Dependency tree for {} ({title}):\n", short_id(id));
    for (key, label) in [("blockers", "Blocked by"), ("blocking", "Blocking")] {
        let rows = match tree.get(key) {
            None => &[][..],
            Some(Value::Array(rows)) => rows.as_slice(),
            _ => return Err(CommandError::connection("invalid dependency tree response")),
        };
        if rows.is_empty() {
            let _ = writeln!(stdout, "\n{label}: (none)");
            continue;
        }
        let _ = writeln!(stdout, "\n{label}:");
        for row in rows {
            let closed = flag(&row["state"], "is_closed")
                || text(&row["state"], "closed_at").is_some_and(|value| !value.trim().is_empty())
                || text(row, "closed_at").is_some_and(|value| !value.trim().is_empty());
            let icon = if closed { '✓' } else { '○' };
            let id = short_id(required_text(row, "id")?);
            let title = escape_terminal_text(text(row, "title").unwrap_or("Unknown"));
            let _ = writeln!(stdout, "  {icon} {id}: {title}");
        }
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn cycles(client: &OperatorClient) -> Result<OperatorOutput, CommandError> {
    let result = dependency_read(client, None, "check_dependency_cycles", &json!({})).await?;
    if result["has_cycles"] == false {
        return Ok(OperatorOutput {
            stdout: "✓ No dependency cycles found\n".to_owned(),
            ..OperatorOutput::default()
        });
    }
    let cycles = result["cycles"]
        .as_array()
        .ok_or_else(|| CommandError::connection("invalid dependency cycles response"))?;
    let mut stderr = format!("Found {} dependency cycles:\n", cycles.len());
    for cycle in cycles {
        let ids = cycle
            .as_array()
            .and_then(|cycle| {
                cycle
                    .iter()
                    .map(|id| id.as_str().map(short_id))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| CommandError::connection("invalid dependency cycle response"))?;
        let _ = writeln!(stderr, "  {}", ids.join(" -> "));
    }
    Ok(OperatorOutput {
        stderr,
        ..OperatorOutput::default()
    })
}

async fn commits(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let task = match resolve_task_record(reference.trim(), cwd, client, false).await? {
        Resolution::Found { task, .. } => task,
        Resolution::Unresolved(mut output) => {
            output.exit = 1;
            return Ok(output);
        }
    };
    let id = escape_terminal_text(required_text(&task, "id")?);
    let commits = match &task["commits"] {
        Value::Null => &[][..],
        Value::Array(commits) => commits.as_slice(),
        _ => return Err(CommandError::connection("invalid task commits response")),
    };
    let mut stdout = if commits.is_empty() {
        format!("No commits linked to task {id}\n")
    } else {
        format!("Commits linked to {id} ({} total):\n", commits.len())
    };
    for sha in commits {
        let sha = sha
            .as_str()
            .ok_or_else(|| CommandError::connection("invalid task commit in daemon response"))?;
        let _ = writeln!(stdout, "  {}", escape_terminal_text(sha));
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn dependency_read(
    client: &OperatorClient,
    project: Option<&str>,
    tool: &str,
    arguments: &Value,
) -> Result<Value, CommandError> {
    let mut body = dependency_request(client, project, tool, arguments).await?;
    dependency_result(&mut body)
}

async fn dependency_request(
    client: &OperatorClient,
    project: Option<&str>,
    tool: &str,
    arguments: &Value,
) -> Result<Value, CommandError> {
    let reply = client
        .request(
            Method::POST,
            &["api", "mcp", "gobby-tasks", "tools", tool],
            &[],
            project,
            Some(arguments),
        )
        .await?;
    server_error(&reply)?;
    reply.into_json()
}

fn dependency_result(body: &mut Value) -> Result<Value, CommandError> {
    let result = body.get("result").unwrap_or(body);
    if let Some(error) = text(result, "error").or_else(|| text(body, "error")) {
        return Err(CommandError {
            code: 1,
            message: escape_terminal_text(error).into_owned(),
        });
    }
    if body["success"] != true || !body["result"].is_object() {
        return Err(CommandError::connection("invalid task dependency response"));
    }
    Ok(body["result"].take())
}

fn short_id(id: &str) -> String {
    let prefix = id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end]);
    escape_terminal_text(prefix).into_owned()
}
