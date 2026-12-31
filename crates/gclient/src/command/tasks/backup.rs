//! Dispatches a local task backup without opening an operator HTTP client.

use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use uuid::Uuid;

use crate::command::click::{Click, ValueOption};
use crate::command::operator::OperatorOutput;
use crate::command::operator_dispatch::OperatorContext;
use crate::command::CommandError;

const CLICK: Click<'_> = Click {
    command: "tasks backup",
    usage: "Usage: gobby tasks backup [OPTIONS]",
};

const HELP: &str = concat!(
    "\n\n  Write current project tasks to a deterministic JSONL backup.\n\n",
    "Options:\n",
    "  --output PATH  Output file path (default: ~/.gobby/backups/<project-\n",
    "                 uuid>/tasks.jsonl)\n",
    "  -q, --quiet    Suppress output\n",
    "  --help         Show this message and exit.\n",
);

pub(in crate::command) async fn run(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    let options = match CLICK.parse(
        arguments,
        &["--quiet", "-q"],
        &[ValueOption {
            long: "--output",
            short: None,
        }],
    ) {
        Ok(options) => options,
        Err(output) => return output,
    };
    if options.has("--help") {
        return CLICK.help(HELP);
    }
    if let Err(output) = CLICK.exact_positions(&options.positions, &[]) {
        return output;
    }
    let quiet = options.has("--quiet") || options.has("-q");
    match backup(context, options.value("--output"), quiet).await {
        Ok(output) => output,
        Err(error) => OperatorOutput::from_error(error),
    }
}

async fn backup(
    context: &OperatorContext,
    explicit: Option<&str>,
    quiet: bool,
) -> Result<OperatorOutput, CommandError> {
    let project_id = project_id(&context.cwd)?;
    let target = match (explicit, project_id) {
        (Some(path), _) => context.cwd.join(path),
        (None, Some(id)) => context
            .gobby_home
            .join("backups")
            .join(id.to_string())
            .join("tasks.jsonl"),
        (None, None) => {
            return Err(error(
                "project_id is required when backup_path is not provided",
            ))
        }
    };
    let mut arguments = vec![
        OsString::from("tasks-backup"),
        OsString::from("--output"),
        target.into_os_string(),
    ];
    if let Some(id) = project_id {
        arguments.extend([
            OsString::from("--project-id"),
            OsString::from(id.to_string()),
        ]);
    }
    let reply = context.gdaemon()?.read(arguments, &[]).await?;
    if reply.exit != 0 {
        return Ok(OperatorOutput {
            exit: reply.exit,
            ..OperatorOutput::default()
        });
    }
    let count = std::str::from_utf8(&reply.stdout)
        .ok()
        .and_then(|count| count.trim().parse::<u64>().ok())
        .ok_or_else(|| error("the task backup returned an invalid count"))?;
    Ok(OperatorOutput {
        stdout: if quiet {
            String::new()
        } else {
            format!("Backed up {count} tasks\n")
        },
        ..OperatorOutput::default()
    })
}

fn project_id(cwd: &Path) -> Result<Option<Uuid>, CommandError> {
    let resolved = cwd
        .canonicalize()
        .map_err(|_| error("the working directory cannot be resolved"))?;
    let marker = resolved
        .ancestors()
        .map(|dir| dir.join(".gobby/project.json"))
        .find(|path| path.exists());
    let Some(data) = marker.and_then(|path| std::fs::read(path).ok()) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&data)
        .map_err(|_| error(".gobby/project.json is not valid UTF-8"))?;
    let project = serde_json::from_str::<Value>(text).ok();
    let Some(id) = project.as_ref().and_then(|project| project.get("id")) else {
        return Ok(None);
    };
    match id {
        Value::Null | Value::Bool(false) => Ok(None),
        Value::String(id) if id.is_empty() => Ok(None),
        Value::String(id) => id
            .parse()
            .map(Some)
            .map_err(|_| error("invalid project_id in .gobby/project.json")),
        _ => Err(error("invalid project_id in .gobby/project.json")),
    }
}

fn error(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {message}"),
    }
}
