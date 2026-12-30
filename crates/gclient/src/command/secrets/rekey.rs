use std::io::{self, BufRead, IsTerminal, Read};

use super::MAX_PASSPHRASE_BYTES;
use super::{append_passphrase, read_hidden, CommandError, OperatorContext, OperatorOutput};

const HELP: &str = "\
Usage: gobby secrets rekey [OPTIONS]\n\n  \
Re-wrap the DEK without re-encrypting secret values.\n\n\
Options:\n  \
--posture [key-file|passphrase]  KEK posture used to wrap the DEK.  [default: key-file]\n  \
--help                         Show this message and exit.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let posture = match arguments {
        [] => Some("key-file"),
        [flag] if flag == "--help" => {
            return OperatorOutput {
                stdout: HELP.into(),
                ..OperatorOutput::default()
            };
        }
        [flag, posture] if flag == "--posture" => Some(posture.as_str()),
        [flag] => flag.strip_prefix("--posture="),
        _ => None,
    };
    let Some(posture @ ("key-file" | "passphrase")) = posture else {
        return OperatorOutput::from_error(CommandError {
            code: 2,
            message: "Error: Invalid secrets rekey arguments.".into(),
        });
    };
    match execute(posture, context).await {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

async fn execute(posture: &str, context: &OperatorContext) -> Result<i32, CommandError> {
    let next = if posture == "passphrase" {
        match passphrase_env("GOBBY_NEW_SECRET_KEK_PASSPHRASE") {
            Some(value) => value,
            None => tokio::task::spawn_blocking(confirmed_passphrase)
                .await
                .map_err(input_error)?
                .map_err(input_error)?,
        }
    } else {
        String::new()
    };
    let daemon = context.gdaemon()?;
    let reply = daemon
        .read_secret(&["secrets", "rekey", "--current-posture"])
        .await?;
    if reply.exit != 0 {
        return Ok(reply.exit);
    }
    let expected = match reply.stdout.as_slice() {
        b"uninitialized\n" => "uninitialized",
        b"key-file\n" => "key-file",
        b"passphrase\n" => "passphrase",
        _ => {
            return Err(CommandError {
                code: 1,
                message: "Error: Could not determine the current secret KEK posture.".into(),
            });
        }
    };
    let current = if expected == "passphrase" {
        match passphrase_env("GOBBY_SECRET_KEK_PASSPHRASE") {
            Some(value) => value,
            None => {
                tokio::task::spawn_blocking(|| prompt_passphrase("Current secret KEK passphrase"))
                    .await
                    .map_err(input_error)?
                    .map_err(input_error)?
            }
        }
    } else {
        String::new()
    };
    let mut frame = Vec::new();
    append_passphrase(&mut frame, &current).map_err(input_error)?;
    append_passphrase(&mut frame, &next).map_err(input_error)?;
    daemon
        .run_secret(
            &[
                "secrets",
                "rekey",
                "--posture",
                posture,
                "--expect-posture",
                expected,
            ],
            Some(&frame),
        )
        .await
}

fn input_error(_: impl std::error::Error) -> CommandError {
    CommandError {
        code: 1,
        message: "Error: Could not read secret KEK passphrase.".into(),
    }
}

fn passphrase_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn confirmed_passphrase() -> io::Result<String> {
    loop {
        let value = prompt_passphrase("Secret KEK passphrase")?;
        let confirmation = read_passphrase("Repeat for confirmation")?;
        if value == confirmation {
            return Ok(value);
        }
        if !io::stdin().is_terminal() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        console::Term::stderr().write_line("Error: The two passphrases do not match.")?;
    }
}

fn prompt_passphrase(prompt: &str) -> io::Result<String> {
    loop {
        let value = read_passphrase(prompt)?;
        if !value.is_empty() {
            return Ok(value);
        }
        if !io::stdin().is_terminal() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
    }
}

fn read_passphrase(prompt: &str) -> io::Result<String> {
    let stdin = io::stdin();
    let value = if stdin.is_terminal() {
        let terminal = console::Term::stderr();
        if !terminal.is_term() {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        }
        terminal.write_str(&format!("{prompt}: "))?;
        read_hidden(&terminal)?
    } else {
        let mut line = Vec::new();
        let read = stdin
            .lock()
            .take((MAX_PASSPHRASE_BYTES + 2) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        String::from_utf8(line).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?
    };
    if value.len() > MAX_PASSPHRASE_BYTES {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(value)
}
