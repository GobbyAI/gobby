//! `gobby postgres backup` and `gobby postgres restore`.
//!
//! `arguments` starts with the command's own word. `gdaemon postgres-backup` does the work, and
//! prints the result or the refusal on this process's own streams.

use std::ffi::OsString;

use gobby_core::pid_file::{probe_daemon_lock, ProbeState};

use super::comms::Console;
use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::option_suggestion::no_such_option;

#[cfg(all(test, unix))]
mod tests;

const OUTPUT: &str = "--output";
const CLEAN: &str = "--clean";
const YES: &str = "--yes";
const ALLOW_UNVERIFIED: &str = "--allow-unverified";
const HELP: &str = "--help";

const QUESTION: &str = "Restore PostgreSQL backup into the configured target database?";

struct Spec {
    name: &'static str,
    usage: &'static str,
    help: &'static str,
    flags: &'static [&'static str],
    /// The option that takes a value.
    valued: Option<&'static str>,
}

const BACKUP: Spec = Spec {
    name: "backup",
    usage: "[OPTIONS]",
    help: "
  Create a verified logical PostgreSQL backup.

Options:
  --output DIRECTORY  Backup directory. Defaults to
                      ~/.gobby/backups/postgres/<UTC timestamp>/.
  --help              Show this message and exit.
",
    flags: &[],
    valued: Some(OUTPUT),
};

const RESTORE: Spec = Spec {
    name: "restore",
    usage: "[OPTIONS] DUMP_OR_DIR",
    help: "
  Restore a verified PostgreSQL backup into the configured target database.

Options:
  --clean             Drop database objects before restoring them from the
                      dump.
  --yes               Restore without an interactive confirmation prompt.
  --allow-unverified  Allow restore when metadata.json and SHA256SUMS are
                      missing.
  --help              Show this message and exit.
",
    flags: &[CLEAN, YES, ALLOW_UNVERIFIED],
    valued: None,
};

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    match Console::stdin() {
        Ok(mut console) => run_with(arguments, context, &mut console).await,
        Err(error) => failed(&error.to_string()),
    }
}

/// Runs the command. The restore's question is asked on `console`.
async fn run_with(
    arguments: &[String],
    context: &OperatorContext,
    console: &mut Console,
) -> OperatorOutput {
    let line = match arguments.split_first() {
        Some((command, rest)) if command == RESTORE.name => restore(rest, context, console),
        Some((_, rest)) => backup(rest, context),
        None => backup(&[], context),
    };
    let line = match line {
        Ok(line) => line,
        Err(output) => return output,
    };
    let exit = match context.gdaemon() {
        Ok(gdaemon) => gdaemon.run(line, &[]).await,
        Err(error) => Err(error),
    };
    match exit {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

/// The command line for `gdaemon`, or the answer when it is not needed.
fn backup(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<Vec<OsString>, OperatorOutput> {
    let words = BACKUP.parse(arguments)?;
    let mut line = vec!["postgres-backup".into(), "backup".into()];
    if let Some(output) = words.value {
        let directory = context.cwd.join(output);
        if directory.exists() && !directory.is_dir() {
            return Err(BACKUP.usage_error(&format!(
                "Invalid value for '{OUTPUT}': Directory '{output}' is a file."
            )));
        }
        line.extend([OsString::from(OUTPUT), directory.into_os_string()]);
    }
    BACKUP.refuse_extra(&words.positions)?;
    Ok(line)
}

/// As [`backup`]. The operator is asked last, when nothing else can refuse here.
fn restore(
    arguments: &[String],
    context: &OperatorContext,
    console: &mut Console,
) -> Result<Vec<OsString>, OperatorOutput> {
    let words = RESTORE.parse(arguments)?;
    let Some((given, extra)) = words.positions.split_first() else {
        return Err(RESTORE.usage_error("Missing argument 'DUMP_OR_DIR'."));
    };
    let source = context.cwd.join(given);
    if given.is_empty() || !source.exists() {
        return Err(RESTORE.usage_error(&format!(
            "Invalid value for 'DUMP_OR_DIR': Path '{given}' does not exist."
        )));
    }
    RESTORE.refuse_extra(extra)?;

    // gdaemon claims the lock itself. This check only spares the operator a question.
    match probe_daemon_lock(&context.gobby_home.join("gobby.pid")) {
        Ok(ProbeState::Absent | ProbeState::StaleReservation) => {}
        Ok(_) => return Err(failed("Stop the daemon first: gobby stop")),
        Err(error) => {
            return Err(failed(&format!(
                "The daemon's lock cannot be read: {error}"
            )))
        }
    }
    if !words.flags.contains(&YES) && !console.confirm(QUESTION)? {
        return Err(OperatorOutput {
            stdout: "Aborted.\n".into(),
            ..OperatorOutput::default()
        });
    }

    let mut line = vec!["postgres-backup".into(), "restore".into(), source.into()];
    line.extend(
        [CLEAN, ALLOW_UNVERIFIED]
            .into_iter()
            .filter(|flag| words.flags.contains(flag))
            .map(OsString::from),
    );
    Ok(line)
}

fn failed(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}

#[derive(Default)]
struct Words<'a> {
    flags: Vec<&'a str>,
    value: Option<&'a str>,
    positions: Vec<&'a str>,
}

impl Spec {
    /// Reads the words as Click does: options in any order, and nothing after `--` is one.
    fn parse<'a>(&self, arguments: &'a [String]) -> Result<Words<'a>, OperatorOutput> {
        let mut read = Words::default();
        let mut help = false;
        let mut words = arguments.iter().map(String::as_str);
        while let Some(word) = words.next() {
            if word == "--" {
                read.positions.extend(words.by_ref());
                break;
            }
            if word.len() < 2 || !word.starts_with('-') {
                read.positions.push(word);
                continue;
            }
            let (name, value) = match word.split_once('=') {
                Some((name, value)) if word.starts_with("--") => (name, Some(value)),
                _ => (word, None),
            };
            if self.valued == Some(name) {
                let value = value.or_else(|| words.next()).ok_or_else(|| {
                    misused_option(&format!("Option '{name}' requires an argument."))
                })?;
                read.value = Some(value);
            } else if name == HELP || self.flags.contains(&name) {
                if value.is_some() {
                    return Err(misused_option(&format!(
                        "Option '{name}' does not take a value."
                    )));
                }
                help |= name == HELP;
                read.flags.push(name);
            } else {
                return Err(self.unknown_option(name));
            }
        }
        if help {
            return Err(OperatorOutput {
                stdout: format!(
                    "Usage: gobby postgres {} {}\n{}",
                    self.name, self.usage, self.help
                ),
                ..OperatorOutput::default()
            });
        }
        Ok(read)
    }

    fn unknown_option(&self, name: &str) -> OperatorOutput {
        // Click reads a word with one dash as short options, and names the first.
        let end = match name.char_indices().nth(2) {
            Some((end, _)) if !name.starts_with("--") => end,
            _ => name.len(),
        };
        let known: Vec<&str> = std::iter::once(HELP)
            .chain(self.flags.iter().copied())
            .chain(self.valued)
            .collect();
        self.usage_error(&no_such_option(&name[..end], &known))
    }

    fn refuse_extra(&self, extra: &[&str]) -> Result<(), OperatorOutput> {
        let noun = match extra.len() {
            0 => return Ok(()),
            1 => "argument",
            _ => "arguments",
        };
        let extra = extra.join(" ");
        Err(self.usage_error(&format!("Got unexpected extra {noun} ({extra})")))
    }

    fn usage_error(&self, message: &str) -> OperatorOutput {
        let message = escape_terminal_text(message);
        let Self { name, usage, .. } = self;
        OperatorOutput {
            exit: 2,
            stderr: format!(
                "Usage: gobby postgres {name} {usage}\n\
                 Try 'gobby postgres {name} --help' for help.\n\nError: {message}\n"
            ),
            ..OperatorOutput::default()
        }
    }
}

/// Click prints these two errors without the usage lines.
fn misused_option(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}
