//! Dispatch a local memory backup without opening an operator HTTP client.

use std::ffi::OsString;

use crate::command::click::{Click, ValueOption};
use crate::command::operator::{escape_terminal_text, OperatorOutput};
use crate::command::operator_dispatch::OperatorContext;
use crate::command::CommandError;

use super::local_backup::{backup_path, error, project_id};

const CLICK: Click<'_> = Click {
    command: "memory backup",
    usage: "Usage: gobby memory backup [OPTIONS]\n",
};

const HELP: &str = concat!(
    "\n\n  Backup memories to JSONL file.\n\n",
    "  Exports project-scoped memories to a JSONL file for backup/disaster\n",
    "  recovery. This runs synchronously and can be used even when the daemon is\n",
    "  not running.\n\n",
    "  Examples:\n\n",
    "      gobby memory backup                           # Export to\n",
    "      ~/.gobby/backups/<id>/\n\n",
    "      gobby memory backup -o ~/backups/mem.jsonl   # Export to custom path\n\n",
    "Options:\n",
    "  -o, --output PATH  Output file path (default: ~/.gobby/backups/<project-\n",
    "                     uuid>/memories.jsonl)\n",
    "  -q, --quiet        Suppress output\n",
    "  --help             Show this message and exit.\n",
);

pub(super) fn arguments(group_arguments: &[String]) -> Option<&[String]> {
    let (first, rest) = group_arguments.split_first()?;
    let (command, arguments) = if first == "--" {
        rest.split_first()?
    } else {
        (first, rest)
    };
    (command == "backup").then_some(arguments)
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let arguments = expand_quiet_clusters(arguments);
    let options = match CLICK.parse(
        &arguments,
        &["--quiet", "-q"],
        &[ValueOption {
            long: "--output",
            short: Some("-o"),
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

fn expand_quiet_clusters(arguments: &[String]) -> Vec<String> {
    let mut parsed = Vec::with_capacity(arguments.len());
    let mut takes_value = false;
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if takes_value {
            parsed.push(word.clone());
            takes_value = false;
            continue;
        }
        if word == "--" {
            parsed.push(word.clone());
            parsed.extend(words.cloned());
            break;
        }
        let option = if let Some(rest) = word.strip_prefix("-q") {
            parsed.push("-q".into());
            let rest = rest.trim_start_matches('q');
            if rest.is_empty() {
                continue;
            }
            format!("-{rest}")
        } else {
            word.clone()
        };
        takes_value = matches!(option.as_str(), "-o" | "--output");
        parsed.push(option);
    }
    parsed
}

async fn backup(
    context: &OperatorContext,
    explicit: Option<&str>,
    quiet: bool,
) -> Result<OperatorOutput, CommandError> {
    let project = project_id(&context.cwd)?;
    let target = backup_path(context, project, explicit)?;
    let mut arguments = vec![
        OsString::from("memory-backup"),
        OsString::from("--output"),
        target.as_os_str().to_owned(),
    ];
    if let Some(id) = project {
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
        .ok_or_else(|| error("the memory backup returned an invalid count"))?;
    let stdout = match (quiet, count) {
        (true, _) => String::new(),
        (false, 0) => "No memories to backup.\n".into(),
        (false, count) => format!(
            "Backed up {count} memories to {}\n",
            escape_terminal_text(&target.to_string_lossy())
        ),
    };
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}
