//! Dormant `tasks diff` (`cli/tasks/commits.py`): resolve the task as `tasks show` does,
//! then page the native `get_task_diff` as Python's `collect_task_diff_text` does.

use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

use super::listing::{click_error, split_option};
use super::{
    escape_terminal_text, resolve_task, server_error, OperatorClient, OperatorOutput, Resolution,
};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const DIFF_TOOL: &[&str] = &["api", "mcp", "gobby-tasks", "tools", "get_task_diff"];
/// `diff_paging.py` `MAX_LIMIT_BYTES`, `MAX_COMMITS_LIMIT` and `MAX_MANIFEST_LIMIT`.
const LIMIT_BYTES: u64 = 30_000;
const COMMITS_LIMIT: u64 = 100;
const MANIFEST_LIMIT: u64 = 200;

struct Options<'a> {
    task: &'a str,
    uncommitted: bool,
    stats: bool,
}

/// One checked page of the native diff.
struct Page {
    content: Vec<u8>,
    byte_end: u64,
    complete: bool,
    commits: u64,
    manifest: u64,
    snapshot_hash: String,
    view_hash: String,
}

impl Page {
    /// Checks the page the way `PageParts::build` makes it: it starts at the requested
    /// offset, ends after exactly its decoded bytes, and is complete at the declared total.
    fn read(page: &Value, offset: u64) -> Option<Self> {
        let content = &page["content"];
        let content = match content["encoding"].as_str()? {
            "utf-8" => content["text"].as_str()?.as_bytes().to_vec(),
            "base64" => STANDARD.decode(content["data"].as_str()?).ok()?,
            _ => return None,
        };
        let byte_end = page["byte_end"].as_u64()?;
        let complete = page["complete"].as_bool()?;
        let served = u64::try_from(content.len()).ok()?;
        if page["byte_start"].as_u64()? != offset
            || offset.checked_add(served)? != byte_end
            || complete != (byte_end >= page["total_bytes"].as_u64()?)
        {
            return None;
        }
        Some(Self {
            content,
            byte_end,
            complete,
            commits: page["commits"]["total"].as_u64()?,
            manifest: page["manifest"]["total"].as_u64()?,
            snapshot_hash: page["snapshot_hash"].as_str()?.to_owned(),
            view_hash: page["view_hash"].as_str()?.to_owned(),
        })
    }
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
    diff(&options, cwd, client)
        .await
        .unwrap_or_else(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            OperatorOutput::from_error(error)
        })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut uncommitted = false;
    let mut stats = false;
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
        if !argument.starts_with("--") {
            // Click walks a short cluster one letter at a time (click/parser.py
            // _match_short_opt); `-u` is the only short option and it is a flag.
            for letter in argument.chars().skip(1) {
                if letter != 'u' {
                    return Err(usage(&no_such_option(&format!("-{letter}"), &[])));
                }
                uncommitted = true;
            }
            continue;
        }
        let (flag, attached) = split_option(argument);
        match flag {
            "--uncommitted" | "--stats" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--uncommitted" => uncommitted = true,
            "--stats" => stats = true,
            "--help" => return Err(help()),
            _ => {
                let long_options = &["--help", "--stats", "--uncommitted"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
        }
    }
    match positionals.as_slice() {
        [] => Err(usage("Missing argument 'TASK'.")),
        [task] => Ok(Options {
            task,
            uncommitted,
            stats,
        }),
        [_, extra, ..] => Err(usage(&format!("Got unexpected extra argument ({extra})"))),
    }
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks diff [OPTIONS] TASK\nTry 'gobby tasks diff --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    stdout(
        concat!(
            "Usage: gobby tasks diff [OPTIONS] TASK\n\n",
            "  Show diff for all commits linked to a task.\n\n",
            "  TASK can be: #N (e.g., #1, #47), path (e.g., 1.2.3), or UUID.\n\n",
            "Options:\n",
            "  -u, --uncommitted  Include uncommitted changes\n",
            "  --stats            Show stats only (no diff content)\n",
            "  --help             Show this message and exit.\n",
        )
        .to_owned(),
    )
}

async fn diff(
    options: &Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (task, project) = match resolve_task(options.task, cwd, client).await? {
        Resolution::Found { task, project } => (task, project),
        // `diff_cmd` exits 1 when `resolve_task_id` finds nothing.
        Resolution::Unresolved(output) => return Ok(OperatorOutput { exit: 1, ..output }),
    };
    let id = task["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(invalid)?
        .to_string();
    // `collect_task_diff_text`: every page joined as bytes, decoded once.
    let mut bytes = Vec::new();
    let mut totals = None;
    let mut offset = 0_u64;
    let mut hashes: Option<(String, String)> = None;
    loop {
        let first = totals.is_none();
        let mut arguments = json!({
            "task_id": id,
            "include_uncommitted": options.uncommitted,
            "offset_bytes": offset,
            "limit_bytes": LIMIT_BYTES,
            "commits_limit": if first { COMMITS_LIMIT } else { 0 },
            "manifest_limit": if first { MANIFEST_LIMIT } else { 0 },
        });
        if let Some((snapshot, view)) = &hashes {
            arguments["snapshot_hash"] = json!(snapshot);
            arguments["view_hash"] = json!(view);
        }
        let page = read_page(client, project.as_deref(), &arguments, offset).await?;
        totals.get_or_insert((page.commits, page.manifest));
        bytes.extend_from_slice(&page.content);
        if page.complete {
            break;
        }
        if page.byte_end <= offset {
            return Err(CommandError::connection(
                "diff paging made no byte progress",
            ));
        }
        offset = page.byte_end;
        hashes = Some((page.snapshot_hash, page.view_hash));
    }
    let (commits, manifest) = totals.ok_or_else(invalid)?;
    let id = escape_terminal_text(&id);
    if options.stats {
        let uncommitted = if options.uncommitted { "True" } else { "False" };
        return Ok(stdout(format!(
            "Task: {id}\nCommits: {commits}\nManifest entries: {manifest}\nIncluded uncommitted changes: {uncommitted}\n"
        )));
    }
    // The patch prints as git produced it (coordinator ruling 5f35855d (c)).
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        return Ok(stdout(if commits == 0 {
            format!("No commits linked to task {id}\n")
        } else {
            "No changes in diff (empty diff)\n".to_owned()
        }));
    }
    Ok(stdout(format!("{text}\n")))
}

async fn read_page(
    client: &OperatorClient,
    project: Option<&str>,
    arguments: &Value,
    offset: u64,
) -> Result<Page, CommandError> {
    let reply = client
        .request(Method::POST, DIFF_TOOL, &[], project, Some(arguments))
        .await?;
    server_error(&reply)?;
    let mut reply = reply.into_json()?;
    // Only an explicit `success: false` is a refusal; any other envelope is malformed.
    match reply.get("success") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err(refusal(&reply)),
        _ => return Err(invalid()),
    }
    let result = reply
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(invalid)?;
    // The native tool answers an unusable task or checkout with `{"error": ...}`.
    if result.get("error").is_some() {
        return Err(refusal(&result));
    }
    Page::read(&result, offset).ok_or_else(invalid)
}

fn refusal(body: &Value) -> CommandError {
    CommandError {
        code: 1,
        message: body["error"]
            .as_str()
            .unwrap_or("task diff failed")
            .to_owned(),
    }
}

fn invalid() -> CommandError {
    CommandError::connection("invalid task diff response")
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
