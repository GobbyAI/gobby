//! Dormant operator comms verbs, as `gobby comms` prints them
//! (`src/gobby/cli/communications.py`).

use std::fmt::Write as _;

use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};

use super::operator::{
    escape_terminal_text, status_error, OperatorClient, OperatorOutput, OperatorReply,
};
use super::CommandError;

mod prompt;

pub use prompt::Console;
use prompt::Stop;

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
const ADD_HELP: &str = "
  Add a new communication channel.

  You will be prompted for type-specific configuration.

Options:
  --help  Show this message and exit.
";
const REMOVE_HELP: &str = "
  Remove a communication channel by name.

Options:
  --yes   Confirm the action without prompting.
  --help  Show this message and exit.
";
const CONFIRM_REMOVE: &str = "Are you sure you want to remove this channel?";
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
const ADD: Spec = Spec {
    path: "comms channels add",
    options: "[OPTIONS] CHANNEL_TYPE NAME",
    help: ADD_HELP,
};
const REMOVE: Spec = Spec {
    path: "comms channels remove",
    options: "[OPTIONS] NAME",
    help: REMOVE_HELP,
};

/// How a channel type's prompt reads its answer, and where the answer goes.
#[derive(Clone, Copy)]
enum Ask {
    /// Hidden, into `secrets`.
    Secret,
    /// Shown, into `config`; required.
    Text,
    /// Shown, into `config`; empty by default, and an empty answer is dropped.
    Optional,
    /// Shown, into `config` as a number.
    Integer,
}

/// Each typed channel's prompts: how each is asked, its key and its label.
fn questions(channel_type: &str) -> Option<&'static [(Ask, &'static str, &'static str)]> {
    use Ask::{Integer, Optional, Secret, Text};
    Some(match channel_type {
        "slack" => &[
            (Secret, "bot_token", "Bot Token"),
            (Secret, "signing_secret", "Signing Secret"),
            (Optional, "default_destination", "Channel ID (optional)"),
        ],
        "telegram" => &[
            (Secret, "bot_token", "Bot Token"),
            (Optional, "default_destination", "Chat ID (optional)"),
        ],
        "discord" => &[
            (Secret, "bot_token", "Bot Token"),
            (Optional, "default_destination", "Channel ID (optional)"),
        ],
        "teams" => &[
            (Secret, "app_id", "App ID"),
            (Secret, "app_password", "App Password"),
        ],
        "email" => &[
            (Secret, "password", "Password"),
            (Text, "smtp_host", "SMTP Host"),
            (Integer, "smtp_port", "SMTP Port"),
            (Text, "imap_host", "IMAP Host"),
            (Integer, "imap_port", "IMAP Port"),
            (Text, "from_address", "From Address"),
        ],
        "sms" => &[
            (Secret, "auth_token", "Auth Token"),
            (Text, "account_sid", "Account SID"),
            (Text, "from_number", "From Number"),
            (
                Optional,
                "webhook_url",
                "Webhook URL (for signature verification, optional)",
            ),
        ],
        _ => return None,
    })
}

/// Run the words after `comms`. Prompts read from `console`, which shows what is printed
/// before each one; the output holds the rest. `send` and `attach` are not ported yet.
pub async fn run(
    arguments: &[String],
    client: &OperatorClient,
    console: &mut Console,
) -> OperatorOutput {
    dispatch(arguments, client, console)
        .await
        .unwrap_or_else(|output| output)
}

/// The error side is a finished output: help, a usage error, an abort or a failed request.
async fn dispatch(
    arguments: &[String],
    client: &OperatorClient,
    console: &mut Console,
) -> Result<OperatorOutput, OperatorOutput> {
    let (spec, rest) = match COMMS.subcommand(arguments)? {
        ("status", rest) => (STATUS, rest),
        ("channels", rest) => match CHANNELS.subcommand(rest)? {
            ("list", rest) => (LIST, rest),
            ("list-default", rest) => (LIST_DEFAULT, rest),
            ("add", rest) => return add(rest, client, console).await,
            ("remove", rest) => return remove(rest, client, console).await,
            (name, _) => return Err(CHANNELS.no_such_command(name)),
        },
        (name, _) => return Err(COMMS.no_such_command(name)),
    };
    spec.words(rest, &[], &[])?;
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
            self.check_option(name, &[])?;
            return Err(self.printed_help());
        }
        Ok((name, rest))
    }

    /// A command's arguments, parsed as Click parses them: `--help` and `flags` are the only
    /// options, and `names` are the required arguments. Returns the arguments and whether a
    /// flag was given. An unknown option is reported before help, and help before a missing
    /// or extra argument.
    fn words<'a>(
        &self,
        arguments: &'a [String],
        flags: &[&str],
        names: &[&str],
    ) -> Result<(Vec<&'a str>, bool), OperatorOutput> {
        let mut help = false;
        let mut flagged = false;
        let mut positions = Vec::new();
        let mut words = arguments.iter().map(String::as_str);
        while let Some(word) = words.next() {
            if word == "--" {
                positions.extend(words.by_ref());
            } else if is_option(word) {
                self.check_option(word, flags)?;
                if word == "--help" {
                    help = true;
                } else {
                    flagged = true;
                }
            } else {
                positions.push(word);
            }
        }
        if help {
            return Err(self.printed_help());
        }
        if let Some(name) = names.get(positions.len()) {
            return Err(self.usage_error(&format!("Missing argument '{name}'.")));
        }
        let extra = &positions[names.len()..];
        if extra.is_empty() {
            return Ok((positions, flagged));
        }
        let noun = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        let extra = extra.join(" ");
        Err(self.usage_error(&format!("Got unexpected extra {noun} ({extra})")))
    }

    /// `--help` and `flags` are the only options. Click reports a short cluster by its first
    /// letter.
    fn check_option(&self, word: &str, flags: &[&str]) -> Result<(), OperatorOutput> {
        let known = |name: &str| name == "--help" || flags.contains(&name);
        if known(word) {
            return Ok(());
        }
        let name = if word.starts_with("--") {
            word.split_once('=').map_or(word, |(name, _)| name)
        } else {
            word.char_indices()
                .nth(2)
                .map_or(word, |(end, _)| &word[..end])
        };
        if known(name) {
            let name = escape_terminal_text(name);
            return Err(OperatorOutput {
                exit: 2,
                stderr: format!("Error: Option '{name}' does not take a value.\n"),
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
    Err(failed(&format!(
        "Failed to fetch {subject}: {}",
        reason(&reply)
    )))
}

/// Why a request was refused: its escaped body, or its status alone when the client dropped
/// the body (a 502, a 503 or an oversized error).
fn reason(reply: &OperatorReply) -> String {
    if reply.text.is_empty() {
        status_error(reply.status)
    } else {
        escape_terminal_text(&reply.text).into_owned()
    }
}

/// Python's `print_error` and exit 1. `message` is already escaped.
fn failed(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stdout: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

/// `comms channels add`: ask for the type's configuration, then create the channel.
async fn add(
    arguments: &[String],
    client: &OperatorClient,
    console: &mut Console,
) -> Result<OperatorOutput, OperatorOutput> {
    let (positions, _) = ADD.words(arguments, &[], &["CHANNEL_TYPE", "NAME"])?;
    let (channel_type, name) = (positions[0], positions[1]);
    console.show(&format!(
        "Configuring {} channel: {}\n",
        escape_terminal_text(channel_type),
        escape_terminal_text(name)
    ));
    let (config, secrets) = configure(channel_type, console)?;
    let secret = !secrets.is_empty();
    let body = json!({
        "name": name,
        "channel_type": channel_type,
        "config": config,
        "secrets": if secret { Value::Object(secrets) } else { Value::Null },
    });
    let path = ["api", "comms", "channels"];
    let reply = client
        .request(Method::POST, &path, &[], None, Some(&body))
        .await
        .map_err(OperatorOutput::from_error)?;
    let name = escape_terminal_text(name);
    if matches!(reply.status, StatusCode::OK | StatusCode::CREATED) {
        return Ok(printed(format!("Channel '{name}' added successfully.\n")));
    }
    // A daemon could quote the submitted secrets back, in any encoding, so a refusal of an
    // add that carried any prints its status alone.
    let reason = if secret {
        status_error(reply.status)
    } else {
        reason(&reply)
    };
    Err(failed(&format!("Failed to add channel: {reason}")))
}

/// A channel's configuration or its secrets, as the add request sends them.
type Fields = Map<String, Value>;

/// The channel's configuration and secrets, as Python asks for them. Empty answers are dropped.
fn configure(
    channel_type: &str,
    console: &mut Console,
) -> Result<(Fields, Fields), OperatorOutput> {
    let mut config = Map::new();
    let mut secrets = Map::new();
    if channel_type == "gobby_chat" {
        console.show("No additional configuration required.\n");
    } else if let Some(questions) = questions(channel_type) {
        for &(ask, key, label) in questions {
            let (map, value) = match ask {
                Ask::Secret => (&mut secrets, Value::from(console.hidden(label)?)),
                Ask::Text => (&mut config, Value::from(console.text(label, None)?)),
                Ask::Optional => (&mut config, Value::from(console.text(label, Some(""))?)),
                Ask::Integer => (&mut config, Value::from(console.integer(label)?)),
            };
            map.insert(key.to_owned(), value);
        }
    } else {
        console.show("Enter raw JSON configuration for this channel type:\n");
        let text = console.text("Config JSON", Some("{}"))?;
        config = match serde_json::from_str(&text) {
            Ok(Value::Object(config)) => config,
            Ok(_) => return Err(failed("Configuration must be a JSON object.")),
            Err(_) => return Err(failed("Invalid JSON configuration.")),
        };
    }
    config.retain(|_, value| value.as_str() != Some(""));
    secrets.retain(|_, value| value.as_str() != Some(""));
    Ok((config, secrets))
}

/// `comms channels remove`: confirm, find the channel's ID by name, then delete it.
async fn remove(
    arguments: &[String],
    client: &OperatorClient,
    console: &mut Console,
) -> Result<OperatorOutput, OperatorOutput> {
    let (positions, confirmed) = REMOVE.words(arguments, &["--yes"], &["NAME"])?;
    let name = positions[0];
    if !confirmed && !console.confirm(CONFIRM_REMOVE)? {
        return Err(Stop::Aborted.into());
    }
    let reply = client
        .request(Method::GET, &["api", "comms", "channels"], &[], None, None)
        .await
        .map_err(OperatorOutput::from_error)?;
    if reply.status != StatusCode::OK {
        return Err(failed("Failed to fetch channels to find ID."));
    }
    let Some(Value::Array(rows)) = reply.body else {
        return Err(OperatorOutput::from_error(CommandError::connection(
            "daemon returned an invalid channel list",
        )));
    };
    let id = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|row| row.get("id").and_then(Value::as_str))
        .filter(|id| !id.is_empty());
    let shown = escape_terminal_text(name);
    let Some(id) = id else {
        return Err(failed(&format!("Channel '{shown}' not found.")));
    };
    let reply = client
        .request(
            Method::DELETE,
            &["api", "comms", "channels", id],
            &[],
            None,
            None,
        )
        .await
        .map_err(OperatorOutput::from_error)?;
    if matches!(reply.status, StatusCode::OK | StatusCode::NO_CONTENT) {
        return Ok(printed(format!(
            "Channel '{shown}' removed successfully.\n"
        )));
    }
    Err(failed(&format!(
        "Failed to remove channel: {}",
        reason(&reply)
    )))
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
