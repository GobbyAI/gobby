//! Dormant operator comms reads, as `gobby comms` prints them
//! (`src/gobby/cli/communications.py`).

use std::fmt::Write as _;

use reqwest::{Method, StatusCode};
use serde_json::Value;

use super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};
use super::CommandError;

mod prompt;

pub use prompt::Console;

#[cfg(test)]
#[path = "../../tests/comms_verb.rs"]
mod tests;

const GROUP_OPTIONS: &str = "[OPTIONS] COMMAND [ARGS]...";
const COMMAND_OPTIONS: &str = "[OPTIONS]";
const COMMS_HELP: &str = "
  Manage communications channels and messages.

Options:
  --help  Show this message and exit.

Commands:
  attach    Send stdin as a redacted text document, or a short omission...
  channels  Manage communication channels.
  send      Send a message to a specific channel.
  status    Show status of enabled channels and message counts.
";
const CHANNELS_HELP: &str = "
  Manage communication channels.

Options:
  --help  Show this message and exit.

Commands:
  add     Add a new communication channel.
  list    List all configured communication channels.
  remove  Remove a communication channel by name.
";
const STATUS_HELP: &str = "
  Show status of enabled channels and message counts.

Options:
  --help  Show this message and exit.
";
const LIST_HELP: &str = "
  List all configured communication channels.

Options:
  --help  Show this message and exit.
";
const LIST_DEFAULT_HELP: &str = "
Options:
  --help  Show this message and exit.
";
/// The bytes Python's two-digit color codes add to a styled cell. Its table counts them.
const COLOR_WIDTH: usize = 9;

/// One command's path after `gobby`, its options line and its help body.
struct Spec {
    path: &'static str,
    options: &'static str,
    help: &'static str,
}

const COMMS: Spec = Spec {
    path: "comms",
    options: GROUP_OPTIONS,
    help: COMMS_HELP,
};
const CHANNELS: Spec = Spec {
    path: "comms channels",
    options: GROUP_OPTIONS,
    help: CHANNELS_HELP,
};
const STATUS: Spec = Spec {
    path: "comms status",
    options: COMMAND_OPTIONS,
    help: STATUS_HELP,
};
const LIST: Spec = Spec {
    path: "comms channels list",
    options: COMMAND_OPTIONS,
    help: LIST_HELP,
};
const LIST_DEFAULT: Spec = Spec {
    path: "comms channels list-default",
    options: COMMAND_OPTIONS,
    help: LIST_DEFAULT_HELP,
};

/// Run the words after `comms`. Prompts read from `console`, which shows what is printed
/// before each one; the output holds the rest. `send` and `attach` are not ported yet.
pub async fn run(
    arguments: &[String],
    client: &OperatorClient,
    _console: &mut Console,
) -> OperatorOutput {
    dispatch(arguments, client)
        .await
        .unwrap_or_else(|output| output)
}

/// The error side is a finished output: help, a usage error or a failed read.
async fn dispatch(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let (spec, rest) = match COMMS.subcommand(arguments)? {
        ("status", rest) => (STATUS, rest),
        ("channels", rest) => match CHANNELS.subcommand(rest)? {
            ("list", rest) => (LIST, rest),
            ("list-default", rest) => (LIST_DEFAULT, rest),
            (name, _) => return Err(CHANNELS.no_such_command(name)),
        },
        (name, _) => return Err(COMMS.no_such_command(name)),
    };
    spec.without_arguments(rest)?;
    if spec.path == STATUS.path {
        let channels = channels(client, "channel status").await?;
        status(&channels).map_err(OperatorOutput::from_error)
    } else {
        let channels = channels(client, "channels").await?;
        list(&channels).map_err(OperatorOutput::from_error)
    }
}

impl Spec {
    fn help(&self) -> String {
        format!("Usage: gobby {} {}\n{}", self.path, self.options, self.help)
    }

    fn printed_help(&self) -> OperatorOutput {
        OperatorOutput {
            stdout: self.help(),
            ..OperatorOutput::default()
        }
    }

    /// A group's command and the words after it. A bare group prints its help as an error.
    fn subcommand<'a>(
        &self,
        arguments: &'a [String],
    ) -> Result<(&'a str, &'a [String]), OperatorOutput> {
        let Some((name, rest)) = arguments.split_first() else {
            return Err(OperatorOutput {
                exit: 2,
                stderr: self.help(),
                ..OperatorOutput::default()
            });
        };
        if is_option(name) {
            self.check_option(name)?;
            return Err(self.printed_help());
        }
        Ok((name, rest))
    }

    /// Accept only `--help`. An unknown option is reported before help or an extra argument.
    fn without_arguments(&self, arguments: &[String]) -> Result<(), OperatorOutput> {
        let mut help = false;
        let mut extra = Vec::new();
        let mut words = arguments.iter().map(String::as_str);
        while let Some(word) = words.next() {
            if word == "--" {
                extra.extend(words.by_ref());
            } else if is_option(word) {
                self.check_option(word)?;
                help = true;
            } else {
                extra.push(word);
            }
        }
        if help {
            return Err(self.printed_help());
        }
        if extra.is_empty() {
            return Ok(());
        }
        let noun = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        let extra = extra.join(" ");
        Err(self.usage_error(&format!("Got unexpected extra {noun} ({extra})")))
    }

    /// `--help` is the only option. Click reports a short cluster by its first letter.
    fn check_option(&self, word: &str) -> Result<(), OperatorOutput> {
        if word == "--help" {
            return Ok(());
        }
        let name = if word.starts_with("--") {
            word.split_once('=').map_or(word, |(name, _)| name)
        } else {
            word.char_indices()
                .nth(2)
                .map_or(word, |(end, _)| &word[..end])
        };
        if name == "--help" {
            return Err(OperatorOutput {
                exit: 2,
                stderr: "Error: Option '--help' does not take a value.\n".into(),
                ..OperatorOutput::default()
            });
        }
        Err(self.usage_error(&format!("No such option '{name}'.")))
    }

    fn no_such_command(&self, name: &str) -> OperatorOutput {
        self.usage_error(&format!("No such command '{name}'."))
    }

    fn usage_error(&self, message: &str) -> OperatorOutput {
        let message = escape_terminal_text(message);
        let Self { path, options, .. } = self;
        OperatorOutput {
            exit: 2,
            stderr: format!(
                "Usage: gobby {path} {options}\nTry 'gobby {path} --help' for help.\n\n\
                 Error: {message}\n"
            ),
            ..OperatorOutput::default()
        }
    }
}

fn is_option(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-')
}

async fn channels(client: &OperatorClient, subject: &str) -> Result<Vec<Value>, OperatorOutput> {
    let reply = client
        .request(Method::GET, &["api", "comms", "channels"], &[], None, None)
        .await
        .map_err(OperatorOutput::from_error)?;
    if reply.status == StatusCode::OK {
        return match reply.body {
            Some(Value::Array(rows)) => Ok(rows),
            _ => Err(OperatorOutput::from_error(CommandError::connection(
                "daemon returned an invalid channel list",
            ))),
        };
    }
    // The client drops the text of a 502, a 503 and an oversized error.
    let reason = if reply.text.is_empty() {
        status_error(reply.status)
    } else {
        escape_terminal_text(&reply.text).into_owned()
    };
    Err(OperatorOutput {
        exit: 1,
        stdout: format!("Error: Failed to fetch {subject}: {reason}\n"),
        ..OperatorOutput::default()
    })
}

fn status(channels: &[Value]) -> Result<OperatorOutput, CommandError> {
    let rows = channels
        .iter()
        .map(|channel| {
            let failed = channel
                .get("init_error")
                .and_then(Value::as_str)
                .is_some_and(|error| !error.is_empty());
            let state = if failed {
                "error"
            } else if flag(channel, "active") {
                "active"
            } else {
                "inactive"
            };
            Ok([
                shown(channel, "name")?,
                shown(channel, "channel_type")?,
                enabled(channel),
                state.to_owned(),
            ])
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    let title = format!("\nChannel Status\n{}\n", "=".repeat(40));
    Ok(table(
        &title,
        [
            ("Name", 0),
            ("Type", 0),
            ("Enabled", 0),
            ("Status", COLOR_WIDTH),
        ],
        &rows,
    ))
}

fn list(channels: &[Value]) -> Result<OperatorOutput, CommandError> {
    let rows = channels
        .iter()
        .map(|channel| {
            let name = shown(channel, "name")?;
            Ok([
                shown(channel, "id")?,
                name,
                shown(channel, "channel_type")?,
                enabled(channel),
            ])
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    Ok(table(
        "",
        [("ID", 0), ("Name", 0), ("Type", 0), ("Enabled", 0)],
        &rows,
    ))
}

/// Python's `print_table`. A column's extra width widens its header and rule, not its cells.
fn table(title: &str, columns: [(&str, usize); 4], rows: &[[String; 4]]) -> OperatorOutput {
    if rows.is_empty() {
        return OperatorOutput {
            stdout: "No communications channels configured.\n".into(),
            ..OperatorOutput::default()
        };
    }
    let mut widths = columns.map(|(name, _)| name.len());
    for row in rows {
        for ((width, cell), (_, extra)) in widths.iter_mut().zip(row).zip(columns) {
            *width = (*width).max(cell.chars().count() + extra);
        }
    }
    let line = |cells: [String; 4]| cells.join(" | ");
    let header = line(std::array::from_fn(|index| {
        format!("{:<1$}", columns[index].0, widths[index])
    }));
    let mut stdout = format!("{title}{header}\n{}\n", "-".repeat(header.len()));
    for row in rows {
        let cells = std::array::from_fn(|index| {
            format!("{:<1$}", row[index], widths[index] - columns[index].1)
        });
        let _ = writeln!(stdout, "{}", line(cells));
    }
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn enabled(channel: &Value) -> String {
    if flag(channel, "enabled") {
        "Yes"
    } else {
        "No"
    }
    .to_owned()
}

fn flag(channel: &Value, key: &str) -> bool {
    channel.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// A text field, escaped for the terminal before it is padded.
fn shown(channel: &Value, key: &str) -> Result<String, CommandError> {
    channel
        .get(key)
        .and_then(Value::as_str)
        .map(|text| escape_terminal_text(text).into_owned())
        .ok_or_else(|| CommandError::connection(format!("daemon returned a channel without {key}")))
}
