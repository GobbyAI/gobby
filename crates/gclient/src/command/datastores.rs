//! `gobby datastores`: `expose` and `rotate-password`.
//!
//! `gdaemon datastores` does the work, and prints the result or the refusal on this process's
//! own streams.

use std::ffi::OsString;

use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::option_suggestion::no_such_option;
use super::rollback::python_repr;

#[cfg(all(test, unix))]
mod tests;

const BIND: &str = "--bind";
const HOST: &str = "--host";
const HELP: &str = "--help";

struct Spec {
    /// The command's words after `gobby`.
    name: &'static str,
    usage: &'static str,
    help: &'static str,
    /// The options that take a value. All of them are required.
    options: &'static [&'static str],
}

const GROUP: Spec = Spec {
    name: "datastores",
    usage: "[OPTIONS] COMMAND [ARGS]...",
    help: "
  Manage hub-side shared datastores.

Options:
  --help  Show this message and exit.

Commands:
  expose           Expose managed datastores on a local Tailscale IPv4...
  rotate-password  Rotate a managed datastore password; never restarts or...
",
    options: &[],
};

const EXPOSE: Spec = Spec {
    name: "datastores expose",
    usage: "[OPTIONS]",
    help: "
  Expose managed datastores on a local Tailscale IPv4 address.

Options:
  --bind IPV4      [required]
  --host DNS_NAME  [required]
  --help           Show this message and exit.
",
    options: &[BIND, HOST],
};

const ROTATE: Spec = Spec {
    name: "datastores rotate-password",
    usage: "[OPTIONS] {postgres|falkordb}",
    help: "
  Rotate a managed datastore password; never restarts or touches Docker.

Options:
  --help  Show this message and exit.
",
    options: &[],
};

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let line = match line(arguments, context) {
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

/// What `gdaemon` is asked, or the answer that needs no `gdaemon`.
fn line(arguments: &[String], context: &OperatorContext) -> Result<Vec<OsString>, OperatorOutput> {
    let Some((command, rest)) = arguments.split_first() else {
        return Err(OperatorOutput {
            exit: 2,
            stderr: GROUP.help_text(),
            ..OperatorOutput::default()
        });
    };
    match command.as_str() {
        "expose" => expose(rest, context),
        "rotate-password" => rotate(rest),
        option if option.len() > 1 && option.starts_with('-') => {
            // An option of the group: its help, or a mistake.
            GROUP.parse(std::slice::from_ref(command))?;
            Err(GROUP.usage_error("Missing command."))
        }
        other => Err(GROUP.usage_error(&format!("No such command {}.", python_repr(other)))),
    }
}

fn expose(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<Vec<OsString>, OperatorOutput> {
    let words = EXPOSE.parse(arguments)?;
    let mut line: Vec<OsString> = ["datastores", "expose", "--assets"].map(Into::into).into();
    line.push(context.gobby_home.join("services").into());
    for option in EXPOSE.options {
        // The last one given counts.
        let given = words.values.iter().rev().find(|(name, _)| name == option);
        let Some((name, value)) = given else {
            return Err(EXPOSE.usage_error(&format!("Missing option '{option}'.")));
        };
        line.extend([OsString::from(name), OsString::from(value)]);
    }
    EXPOSE.refuse_extra(&words.positions)?;
    Ok(line)
}

fn rotate(arguments: &[String]) -> Result<Vec<OsString>, OperatorOutput> {
    let words = ROTATE.parse(arguments)?;
    let Some((service, extra)) = words.positions.split_first() else {
        return Err(ROTATE.usage_error(
            "Missing argument '{postgres|falkordb}'. Choose from:\n\tpostgres,\n\tfalkordb",
        ));
    };
    if !["postgres", "falkordb"].contains(service) {
        return Err(ROTATE.usage_error(&format!(
            "Invalid value for '{{postgres|falkordb}}': {} is not one of 'postgres', 'falkordb'.",
            python_repr(service)
        )));
    }
    ROTATE.refuse_extra(extra)?;
    Ok(["datastores", "rotate-password", service]
        .map(Into::into)
        .into())
}

#[derive(Default)]
struct Words<'a> {
    values: Vec<(&'a str, &'a str)>,
    positions: Vec<&'a str>,
}

impl Spec {
    /// Click's reading of the words. The help is an `Err`, because nothing runs after it.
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
            if self.options.contains(&name) {
                let value = value.or_else(|| words.next()).ok_or_else(|| {
                    misused_option(&format!("Option '{name}' requires an argument."))
                })?;
                read.values.push((name, value));
            } else if name == HELP {
                if value.is_some() {
                    return Err(misused_option(&format!(
                        "Option '{name}' does not take a value."
                    )));
                }
                help = true;
            } else {
                return Err(self.unknown_option(name));
            }
        }
        if help {
            return Err(OperatorOutput {
                stdout: self.help_text(),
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
        let known: Vec<&str> = self.options.iter().copied().chain([HELP]).collect();
        self.usage_error(&escape_terminal_text(&no_such_option(&name[..end], &known)))
    }

    fn refuse_extra(&self, extra: &[&str]) -> Result<(), OperatorOutput> {
        let noun = match extra.len() {
            0 => return Ok(()),
            1 => "argument",
            _ => "arguments",
        };
        let extra = extra.join(" ");
        Err(self.usage_error(&escape_terminal_text(&format!(
            "Got unexpected extra {noun} ({extra})"
        ))))
    }

    fn help_text(&self) -> String {
        format!("Usage: gobby {} {}\n{}", self.name, self.usage, self.help)
    }

    /// `message` holds no raw word of the caller: a control character in it would reach the
    /// terminal.
    fn usage_error(&self, message: &str) -> OperatorOutput {
        let Self { name, usage, .. } = self;
        OperatorOutput {
            exit: 2,
            stderr: format!(
                "Usage: gobby {name} {usage}\nTry 'gobby {name} --help' for help.\n\n\
                 Error: {message}\n"
            ),
            ..OperatorOutput::default()
        }
    }
}

/// Click finds these before it knows the command, so they come without its usage.
fn misused_option(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}
