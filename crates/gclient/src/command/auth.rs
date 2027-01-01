//! Dormant native operator verbs for the installed user's credentials and API keys.

mod keys;
pub(super) use keys::node_upload_request;

use uuid::Uuid;

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

const AUTH: Click<'static> = Click {
    command: "auth",
    usage: "Usage: gobby auth [OPTIONS] COMMAND [ARGS]...\n",
};
const KEY: Click<'static> = Click {
    command: "auth key",
    usage: "Usage: gobby auth key [OPTIONS] [COMMAND] [ARGS]...\n",
};
const LIST: Click<'static> = Click {
    command: "auth key list",
    usage: "Usage: gobby auth key list [OPTIONS]\n",
};
const REVOKE: Click<'static> = Click {
    command: "auth key revoke",
    usage: "Usage: gobby auth key revoke [OPTIONS] KEY_ID\n",
};
const CREDENTIALS: Click<'static> = Click {
    command: "auth credentials",
    usage: "Usage: gobby auth credentials [OPTIONS]\n",
};
const AUTH_HELP: &str = concat!(
    "\n  Manage web credentials and API keys.\n\n",
    "Options:\n  --help  Show this message and exit.\n\n",
    "Commands:\n",
    "  credentials  Reset the installed user's web UI password.\n",
    "  key          Inspect and manage this node's API keys.\n",
);
const KEY_HELP: &str = concat!(
    "\n  Inspect and manage this node's API keys.\n\n",
    "Options:\n",
    "  --show        Print the enrolled key's hint and id.\n",
    "  --rotate      Rotate the key; invalidates outstanding managed capability\n",
    "                tokens.\n",
    "  --mint LABEL  Mint an additional key, shown once, without changing\n",
    "                bootstrap.\n",
    "  --help        Show this message and exit.\n\n",
    "Commands:\n",
    "  list    List your keys, marking this bootstrap's current key.\n",
    "  revoke  Revoke one of your keys, except this bootstrap's current key.\n",
);
const HELP_OPTION: &str = "\n\nOptions:\n  --help  Show this message and exit.\n";

enum Operation<'a> {
    Show,
    Mint(&'a str),
    Rotate,
    List,
    Revoke(Uuid),
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (command, arguments) = match AUTH.subcommand(arguments, AUTH_HELP) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    match command {
        "credentials" => credentials(arguments, context).await,
        "key" => match key_operation(arguments) {
            Ok(operation) => keys::run(operation, context)
                .await
                .unwrap_or_else(runtime_error),
            Err(output) => output,
        },
        other => AUTH.unknown_command(other),
    }
}

async fn credentials(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    if let Err(output) = no_arguments(
        &CREDENTIALS,
        arguments,
        "Reset the installed user's web UI password.",
    ) {
        return output;
    }
    let daemon = match context.gdaemon() {
        Ok(daemon) => daemon,
        Err(error) => return OperatorOutput::from_error(error),
    };
    match daemon.run(["auth-credentials"], &[]).await {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn key_operation(arguments: &[String]) -> Result<Operation<'_>, OperatorOutput> {
    let mut words = arguments.iter().enumerate();
    let mut split = arguments.len();
    let mut after_separator = false;
    while let Some((index, word)) = words.next() {
        match word.as_str() {
            "--mint" => {
                words.next();
            }
            "--" => {
                split = index;
                after_separator = true;
                break;
            }
            _ if !word.starts_with('-') || word == "-" => {
                split = index;
                break;
            }
            _ => {}
        }
    }
    let options = KEY.parse(
        &arguments[..split],
        &["--show", "--rotate", "--help"],
        &[ValueOption {
            long: "--mint",
            short: None,
        }],
    )?;
    if options.has("--help") {
        return Err(KEY.help(KEY_HELP));
    }
    let subcommand = &arguments[split + usize::from(after_separator)..];
    let show = options.has("--show");
    let rotate = options.has("--rotate");
    let mint = options.value("--mint");
    let selected = usize::from(show) + usize::from(rotate) + usize::from(mint.is_some());
    if selected > 1 || (selected == 1 && !subcommand.is_empty()) {
        return Err(
            KEY.usage_error("--show, --rotate, --mint, and subcommands are mutually exclusive")
        );
    }
    match subcommand {
        [name, rest @ ..] if name == "list" => {
            no_arguments(
                &LIST,
                rest,
                "List your keys, marking this bootstrap's current key.",
            )?;
            Ok(Operation::List)
        }
        [name, rest @ ..] if name == "revoke" => revoke(rest),
        [name, ..] => Err(KEY.unknown_command(name)),
        [] if show => Ok(Operation::Show),
        [] if rotate => Ok(Operation::Rotate),
        [] => mint.map(Operation::Mint).ok_or_else(|| KEY.help(KEY_HELP)),
    }
}

fn revoke(arguments: &[String]) -> Result<Operation<'_>, OperatorOutput> {
    let parsed = REVOKE.parse(arguments, &["--help"], &[])?;
    if parsed.has("--help") {
        return Err(REVOKE.help(&format!(
            "\n  Revoke one of your keys, except this bootstrap's current key.{HELP_OPTION}"
        )));
    }
    REVOKE.exact_positions(&parsed.positions, &["KEY_ID"])?;
    let value = parsed.positions[0];
    value.parse().map(Operation::Revoke).map_err(|_| {
        REVOKE.usage_error(&format!(
            "Invalid value for 'KEY_ID': {} is not a valid UUID.",
            python_repr(value)
        ))
    })
}

fn no_arguments(
    click: &Click<'_>,
    arguments: &[String],
    description: &str,
) -> Result<(), OperatorOutput> {
    let parsed = click.parse(arguments, &["--help"], &[])?;
    if parsed.has("--help") {
        return Err(click.help(&format!("\n  {description}{HELP_OPTION}")));
    }
    click.exact_positions(&parsed.positions, &[])
}

fn runtime_error(error: anyhow::Error) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_text(&error.to_string())),
        ..OperatorOutput::default()
    }
}
