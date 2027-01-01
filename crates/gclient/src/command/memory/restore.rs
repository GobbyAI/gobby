//! Restore a caller-local backup through the hub or the local one-shot.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use gobby_core::{deployment::resolve_links, python_gobby_home};
use reqwest::{
    header::{CONTENT_LENGTH, CONTENT_TYPE},
    StatusCode,
};
use serde_json::Value;
use uuid::Uuid;

use super::super::{
    auth::node_upload_request,
    click::{Click, ValueOption},
    operator::{escape_terminal_text, OperatorClient, OperatorOutput, OperatorReply},
    operator_dispatch::OperatorContext,
};

const RESTORE_UPLOAD: &str = "/api/memories/backup/restore";
const RESTORE_UNKNOWN: &str = "Memory restore outcome is unknown. Do not retry. Inspect the hub with `gobby memory list --project <project>` for each affected project.";

const RESTORE: Click<'static> = Click {
    command: "memory restore",
    usage: "Usage: gobby memory restore [OPTIONS]\n",
};
const HELP: &str = concat!(
    "\n  Restore memories from a JSONL backup file.\n\n",
    "  Imports memories from a JSONL file into the database. This runs synchronously\n",
    "  and is the explicit CLI path for reading the machine-local project backup.\n\n",
    "  Examples:\n\n",
    "      gobby memory restore\n\n",
    "      gobby memory restore --input ~/backups/mem.jsonl\n\n",
    "Options:\n",
    "  --input PATH   Input file path (default: ~/.gobby/backups/<project-\n",
    "                 uuid>/memories.jsonl)\n",
    "  -q, --quiet    Suppress output\n",
    "  --help         Show this message and exit.\n",
);

pub(in crate::command) async fn run(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    execute(arguments, context)
        .await
        .unwrap_or_else(|output| output)
}

async fn execute(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    let values = [ValueOption {
        long: "--input",
        short: None,
    }];
    let args = RESTORE.parse(arguments, &["--quiet", "-q"], &values)?;
    if args.has("--help") {
        return Ok(RESTORE.help(HELP));
    }
    RESTORE.exact_positions(&args.positions, &[])?;
    let quiet = args.has("--quiet") || args.has("-q");
    let input = args.value("--input").filter(|path| !path.is_empty());
    let path = match input {
        Some(path) => {
            let expanded = if path.starts_with('~') {
                python_gobby_home(Some(OsStr::new(path))).map_err(|_| {
                    failure("The backup path's home directory could not be resolved")
                })?
            } else {
                PathBuf::from(path)
            };
            let absolute = context.cwd.join(expanded);
            resolve_links(&absolute)
                .map_err(|_| failure("The backup path could not be resolved"))?
        }
        None => default_backup_path(context)?,
    };
    let shown = path.to_string_lossy();
    let shown = escape_terminal_text(&shown);
    if !path.is_file() {
        if input.is_some() {
            return Err(failure(&format!("Memory backup not found: {shown}")));
        }
        return Ok(output(
            quiet,
            format!("No memory backup found at {shown}\n"),
        ));
    }

    let node_restored = restore_node_backup(context, &path).await?;
    let count = match node_restored {
        Some(count) => count,
        None => {
            let daemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
            let reply = daemon
                .read(
                    [
                        OsStr::new("memory-restore"),
                        OsStr::new("--input"),
                        path.as_os_str(),
                    ],
                    &[],
                )
                .await
                .map_err(OperatorOutput::from_error)?;
            if reply.exit != 0 {
                return Ok(OperatorOutput {
                    exit: reply.exit,
                    ..OperatorOutput::default()
                });
            }
            std::str::from_utf8(&reply.stdout)
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .ok_or_else(|| failure("The memory restore one-shot returned an invalid count"))?
        }
    };
    let message = if count == 0 {
        "No memories restored.\n".to_owned()
    } else {
        format!("Restored {count} memories from {shown}\n")
    };
    Ok(output(quiet, message))
}

async fn restore_node_backup(
    context: &OperatorContext,
    path: &Path,
) -> Result<Option<usize>, OperatorOutput> {
    let Some(request) = node_upload_request(context, RESTORE_UPLOAD)
        .map_err(|error| failure(&error.to_string()))?
    else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| failure("could not open the memory backup"))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| failure("could not read the memory backup metadata"))?;
    if !metadata.is_file() {
        return Err(failure("the memory backup is not a regular file"));
    }
    let reply = request
        .header(CONTENT_TYPE, "application/x-ndjson")
        .header(CONTENT_LENGTH, metadata.len())
        .body(file)
        .send()
        .await
        .map_err(|error| {
            if error.is_connect() {
                failure("could not reach the hub for memory restore")
            } else {
                failure(RESTORE_UNKNOWN)
            }
        })?;
    let reply = OperatorClient::bounded_reply(reply)
        .await
        .map_err(|_| failure(RESTORE_UNKNOWN))?;
    if !reply.status.is_success() {
        return Err(restore_refusal(&reply));
    }
    let restored = reply
        .body
        .as_ref()
        .and_then(|body| body.get("restored"))
        .and_then(Value::as_u64)
        .and_then(|restored| usize::try_from(restored).ok())
        .ok_or_else(|| failure(RESTORE_UNKNOWN))?;
    Ok(Some(restored))
}

fn restore_refusal(reply: &OperatorReply) -> OperatorOutput {
    let message = match reply.status {
        StatusCode::FORBIDDEN => {
            "Hub refused memory restore: operator API credentials are required"
        }
        StatusCode::PAYLOAD_TOO_LARGE => {
            "Memory backup exceeds the hub's memory_backup.restore_max_bytes limit"
        }
        StatusCode::UNPROCESSABLE_ENTITY => {
            match reply.body.as_ref().and_then(|body| body["detail"].as_str()) {
                Some(detail @ ("Memory backup is not valid UTF-8"
                | "Memory backup has invalid records or references a project that does not exist")) => detail,
                Some(detail) if safe_record_detail(detail) => detail,
                _ => "Hub rejected invalid memory backup records",
            }
        }
        status if status.is_server_error() => RESTORE_UNKNOWN,
        status => {
            return failure(&format!(
                "Hub refused memory restore (HTTP {})",
                status.as_u16()
            ))
        }
    };
    failure(message)
}

fn safe_record_detail(detail: &str) -> bool {
    let Some((line, reason)) = detail
        .strip_prefix("invalid memory backup record on line ")
        .and_then(|detail| detail.split_once(": "))
    else {
        return false;
    };
    line.parse::<usize>().is_ok_and(|line| line > 0)
        && matches!(
            reason,
            "invalid JSON"
                | "record must be a memory object"
                | "invalid UUID"
                | "duplicate memory ID"
                | "content must be non-empty"
                | "invalid memory type"
                | "tags must be a list of strings"
                | "source must be user or agent"
                | "is_global must be a boolean"
                | "invalid optional text"
                | "invalid timestamp"
        )
}

fn default_backup_path(context: &OperatorContext) -> Result<PathBuf, OperatorOutput> {
    let cwd = context
        .cwd
        .canonicalize()
        .map_err(|_| failure("The working directory could not be resolved"))?;
    let mut path = context.cwd.join(&context.gobby_home).join("backups");
    if let Some(bytes) = cwd
        .ancestors()
        .map(|ancestor| ancestor.join(".gobby/project.json"))
        .find(|marker| marker.exists())
        .and_then(|marker| fs::read(marker).ok())
    {
        let json =
            std::str::from_utf8(&bytes).map_err(|_| failure("project.json is not valid UTF-8"))?;
        let project = serde_json::from_str::<Value>(json)
            .ok()
            .and_then(|data| Uuid::parse_str(data.get("id")?.as_str()?).ok());
        if let Some(project) = project {
            path.push(project.to_string());
        }
    }
    Ok(path.join("memories.jsonl"))
}

fn output(quiet: bool, message: String) -> OperatorOutput {
    OperatorOutput {
        stdout: if quiet { String::new() } else { message },
        ..OperatorOutput::default()
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}
