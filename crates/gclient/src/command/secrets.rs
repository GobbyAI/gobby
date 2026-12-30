use std::io::{self, IsTerminal, Read};

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::CommandError;

mod rekey;

const MAX_PASSPHRASE_BYTES: usize = 1024 * 1024;
const USAGE: &str = "Usage: gobby secrets [OPTIONS] COMMAND [ARGS]...\n";
const HELP: &str = "\
Usage: gobby secrets [OPTIONS] COMMAND [ARGS]...\n\n  \
Manage encrypted secrets (API keys, tokens, etc.).\n\n\
Options:\n  --help  Show this message and exit.\n\n\
Commands:\n  \
delete  Delete a secret by NAME.\n  \
get     Check if a secret exists (does NOT reveal the value).\n  \
list    List stored secrets (metadata only, never values).\n  \
rekey   Re-wrap the DEK without re-encrypting secret values.\n  \
set     Store a secret.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let Some(verb) = arguments.first().map(String::as_str) else {
        return OperatorOutput {
            exit: 2,
            stderr: HELP.into(),
            ..OperatorOutput::default()
        };
    };
    match verb {
        "--help" => OperatorOutput {
            stdout: HELP.into(),
            ..OperatorOutput::default()
        },
        "set" if !safe_set_arguments(&arguments[1..]) => OperatorOutput {
            exit: 2,
            stderr: "Error: Invalid secrets set arguments. Supply the value on stdin or at the prompt.\n".into(),
            ..OperatorOutput::default()
        },
        "get" | "list" | "set" | "delete" => match forward(arguments, context).await {
            Ok(exit) => OperatorOutput {
                exit,
                ..OperatorOutput::default()
            },
            Err(error) => OperatorOutput::from_error(error),
        },
        "rekey" => rekey::run(&arguments[1..], context).await,
        _ => {
            let error = if verb.starts_with('-') {
                let option = verb.split_once('=').map_or(verb, |(option, _)| option);
                format!("No such option {}.", python_repr(option))
            } else {
                format!("No such command {}.", python_repr(verb))
            };
            OperatorOutput {
                exit: 2,
                stderr: format!("{USAGE}Try 'gobby secrets --help' for help.\n\nError: {error}\n"),
                ..OperatorOutput::default()
            }
        }
    }
}

fn safe_set_arguments(arguments: &[String]) -> bool {
    let mut arguments = arguments.iter().map(String::as_str);
    let mut named = false;
    let mut help = false;
    while let Some(argument) = arguments.next() {
        match argument {
            "--" => return !named && arguments.count() == 1,
            "--stdin" | "--global" => {}
            "--help" => help = true,
            "--project" | "--category" | "--description" | "-d" => {
                if arguments.next().is_none_or(|value| value.starts_with('-')) {
                    return false;
                }
            }
            _ if argument.starts_with("--project=")
                || argument.starts_with("--category=")
                || argument.starts_with("--description=")
                || argument.starts_with("-d") => {}
            _ if !named && !argument.starts_with('-') => named = true,
            _ => return false,
        }
    }
    named || help
}

async fn forward(arguments: &[String], context: &OperatorContext) -> Result<i32, CommandError> {
    let daemon = context.gdaemon()?;
    let mut argv = vec!["secrets"];
    let set = arguments[0] == "set";
    let has_flag = |flag: &str| {
        arguments
            .iter()
            .take_while(|argument| argument.as_str() != "--")
            .any(|argument| argument.as_str() == flag)
    };
    let prepare_input = set && !has_flag("--help");
    let prompt = prepare_input && !has_flag("--stdin");
    let passphrase = prepare_input
        .then(|| std::env::var("GOBBY_SECRET_KEK_PASSPHRASE").ok())
        .flatten();
    if passphrase.is_some() {
        argv.push("--passphrase-stdin");
    }
    if prompt {
        argv.extend(["set", "--prompted-stdin"]);
        argv.extend(arguments[1..].iter().map(String::as_str));
    } else {
        argv.extend(arguments.iter().map(String::as_str));
    }
    let frame = if prompt || passphrase.is_some() {
        Some(
            tokio::task::spawn_blocking(move || input_frame(passphrase, prompt))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| CommandError {
                    code: 1,
                    message: "Error: Could not read secret input. Use --stdin for piped input."
                        .into(),
                })?,
        )
    } else {
        None
    };
    daemon.run_secret(&argv, frame.as_deref()).await
}

fn input_frame(passphrase: Option<String>, prompt: bool) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    if let Some(passphrase) = passphrase {
        append_passphrase(&mut frame, &passphrase)?;
    }
    if prompt {
        let terminal = console::Term::stderr();
        if !terminal.is_term() || !io::stdin().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "terminal required",
            ));
        }
        terminal.write_str("Secret value: ")?;
        frame.extend(read_hidden(&terminal)?.into_bytes());
    } else {
        io::stdin().read_to_end(&mut frame)?;
    }
    Ok(frame)
}

fn append_passphrase(frame: &mut Vec<u8>, passphrase: &str) -> io::Result<()> {
    let length = u32::try_from(passphrase.len())
        .ok()
        .filter(|_| passphrase.len() <= MAX_PASSPHRASE_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "passphrase is too long"))?;
    frame.extend(length.to_be_bytes());
    frame.extend_from_slice(passphrase.as_bytes());
    Ok(())
}

#[cfg(not(windows))]
fn read_hidden(terminal: &console::Term) -> io::Result<String> {
    terminal.read_secure_line()
}

#[cfg(windows)]
fn read_hidden(terminal: &console::Term) -> io::Result<String> {
    use console::Key;

    let mut value = String::new();
    loop {
        match terminal.read_key_raw()? {
            Key::Enter => {
                terminal.write_line("")?;
                return Ok(value);
            }
            Key::Backspace => {
                // Remove a whole character even when it occupies multiple UTF-8 bytes.
                let _ = value.pop();
            }
            Key::Tab => value.push('\t'),
            Key::Char(character) if !character.is_control() => value.push(character),
            Key::CtrlC | Key::Escape => {
                terminal.write_line("")?;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            _ => {}
        }
    }
}
