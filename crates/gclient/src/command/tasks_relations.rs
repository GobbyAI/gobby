use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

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
const AUTO: Click<'static> = Click {
    command: "tasks commit auto",
    usage: "Usage: gobby tasks commit auto [OPTIONS]\n",
};
const LINK: Click<'static> = Click {
    command: "tasks commit link",
    usage: "Usage: gobby tasks commit link [OPTIONS] TASK COMMIT_SHA\n",
};
const UNLINK: Click<'static> = Click {
    command: "tasks commit unlink",
    usage: "Usage: gobby tasks commit unlink [OPTIONS] TASK COMMIT_SHA\n",
};
const AUTO_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--task",
        short: Some("-t"),
    },
    ValueOption {
        long: "--since",
        short: Some("-s"),
    },
];
const REASON: &[ValueOption] = &[ValueOption {
    long: "--reason",
    short: None,
}];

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
        "auto" | "link" | "unlink" => commit_write(verb, rest, cwd, client)
            .await
            .unwrap_or_else(OperatorOutput::from_error),
        _ => COMMIT.unknown_command(verb),
    }
}

async fn commit_write(
    verb: &str,
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (click, options, positions, help) = match verb {
        "auto" => (
            &AUTO,
            AUTO_OPTIONS,
            &[][..],
            concat!(
                "\n  Auto-link commits that mention task IDs.\n\n",
                "  Scans commit messages for task ID patterns: - [gt-xxxxx] - bracket format -\n",
                "  gt-xxxxx: - colon format - Implements/Fixes/Closes gt-xxxxx\n\n",
                "Options:\n",
                "  -t, --task TEXT   Filter to specific task ID\n",
                "  -s, --since TEXT  Git --since parameter (e.g., '1 week ago')\n",
                "  --help            Show this message and exit.\n",
            ),
        ),
        "link" => (
            &LINK,
            &[][..],
            &["TASK", "COMMIT_SHA"][..],
            concat!(
                "\n  Link a commit to a task.\n\n",
                "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID. COMMIT_SHA:\n",
                "  Git commit SHA (short or full)\n\n",
                "Options:\n  --help  Show this message and exit.\n",
            ),
        ),
        _ => (
            &UNLINK,
            REASON,
            &["TASK", "COMMIT_SHA"][..],
            concat!(
                "\n  Unlink a commit from a task.\n\n",
                "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID. COMMIT_SHA:\n",
                "  Git commit SHA to remove Landed commits stay linked. The reason is recorded\n",
                "  on the task's lifecycle.\n\n",
                "Options:\n",
                "  --reason TEXT  Why the commit no longer belongs to the task.  [required]\n",
                "  --help         Show this message and exit.\n",
            ),
        ),
    };
    let parsed = match click.parse(arguments, &[], options) {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(click.help(help));
    }
    if let Err(output) = click.exact_positions(&parsed.positions, positions) {
        return Ok(output);
    }
    let mut body = json!({});
    if verb == "auto" {
        for (option, name) in [("--task", "task_id"), ("--since", "since")] {
            if let Some(value) = parsed.value(option) {
                body[name] = json!(value);
            }
        }
    } else {
        body["task_id"] = json!(parsed.positions[0]);
        body["commit_sha"] = json!(parsed.positions[1]);
        if verb == "unlink" {
            let Some(reason) = parsed.value("--reason") else {
                return Ok(click.usage_error("Missing option '--reason'."));
            };
            body["reason"] = json!(reason);
        }
    }
    if let Some(root) = commit_checkout_root(cwd).await? {
        body["project_path"] = json!(root);
    }
    let project = client.resolve_project(cwd, None).await?;
    let reply = client
        .request(
            Method::POST,
            &["api", "operator", "tasks", "commit", verb],
            &[],
            project.as_deref(),
            Some(&body),
        )
        .await?;
    server_error(&reply)?;
    let response = reply.into_json().map_err(|error| CommandError {
        code: error.code,
        message: format!("Error: {}", error.message),
    })?;
    if let Some(error) = text(&response, "error") {
        return Err(CommandError {
            code: 1,
            message: format!("Error: {}", escape_terminal_text(error)),
        });
    }
    let stdout = if verb == "auto" {
        render_commit_scan(&response)?
    } else {
        render_commit_write(&response, verb, parsed.positions[1])?
    };
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn commit_checkout_root(cwd: &Path) -> Result<Option<String>, CommandError> {
    let mut command = tokio::process::Command::new("git");
    command
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .args(["rev-parse", "--show-toplevel"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .map_err(|_| CommandError::connection("Git checkout lookup timed out"))?
        .map_err(|_| CommandError::connection("could not run Git to find the checkout"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.starts_with("fatal: not a git repository")
            || error.starts_with("fatal: this operation must be run in a work tree")
        {
            return Ok(None);
        }
        return Err(CommandError::connection(
            "Git could not identify the checkout",
        ));
    }
    let root = String::from_utf8(output.stdout)
        .map_err(|_| CommandError::usage("Git checkout path is not valid UTF-8"))?;
    Ok(Some(root.strip_suffix('\n').unwrap_or(&root).to_owned()))
}

fn render_commit_write(
    body: &Value,
    verb: &str,
    requested_sha: &str,
) -> Result<String, CommandError> {
    let task = escape_terminal_text(required_text(body, "task_id")?);
    let commits = body["commits"]
        .as_array()
        .ok_or_else(|| CommandError::connection("invalid task commit response"))?;
    let count = commits.len();
    let mut stdout = if verb == "link" {
        let sha = commits
            .last()
            .and_then(Value::as_str)
            .unwrap_or(requested_sha);
        format!(
            "Linked commit {} to task {task}\n",
            escape_terminal_text(sha)
        )
    } else {
        format!(
            "Unlinked commit {} from task {task}\n",
            escape_terminal_text(requested_sha)
        )
    };
    match (verb, count) {
        ("link", 0) => {}
        ("link", _) => {
            let _ = writeln!(stdout, "Total commits: {count}");
        }
        (_, 0) => stdout.push_str("No commits linked\n"),
        _ => {
            let _ = writeln!(stdout, "Remaining commits: {count}");
        }
    }
    Ok(stdout)
}

fn render_commit_scan(body: &Value) -> Result<String, CommandError> {
    let invalid = || CommandError::connection("invalid task commit scan response");
    let total = body["total_linked"].as_u64().ok_or_else(invalid)?;
    let skipped = body["skipped"].as_u64().ok_or_else(invalid)?;
    let mut stdout = if total == 0 {
        "No new commits linked\n".to_owned()
    } else {
        format!("Linked {total} commits:\n")
    };
    if total != 0 {
        let tasks = body["linked_tasks"].as_object().ok_or_else(invalid)?;
        for (task, commits) in tasks {
            for commit in commits.as_array().ok_or_else(invalid)? {
                let commit = escape_terminal_text(commit.as_str().ok_or_else(invalid)?);
                let _ = writeln!(stdout, "  {commit} -> {}", escape_terminal_text(task));
            }
        }
    }
    if skipped != 0 {
        let _ = writeln!(
            stdout,
            "Skipped {skipped} (already linked or task not found)"
        );
    }
    Ok(stdout)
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
