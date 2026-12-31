//! Resolve the caller's backup path and hand it to the local restore one-shot.

use std::{ffi::OsStr, fs, path::PathBuf};

use gobby_core::{deployment::resolve_links, python_gobby_home};
use serde_json::Value;
use uuid::Uuid;

use super::super::{
    click::{Click, ValueOption},
    operator::{escape_terminal_text, OperatorOutput},
    operator_dispatch::OperatorContext,
};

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
    let count = std::str::from_utf8(&reply.stdout)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .ok_or_else(|| failure("The memory restore one-shot returned an invalid count"))?;
    let message = if count == 0 {
        "No memories restored.\n".to_owned()
    } else {
        format!("Restored {count} memories from {shown}\n")
    };
    Ok(output(quiet, message))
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
