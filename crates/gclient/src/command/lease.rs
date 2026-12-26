//! Inspect or change the daemon's active lease through its admin routes.

use std::fmt::Write as _;

use reqwest::Method;
use serde_json::Value;

use super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::CommandError;

const USAGE: &str = "Usage: gobby lease status|promote [--json]\n       gobby lease recover --yes [--stale-after SECONDS] [--json]\n";

#[derive(Clone, Copy)]
enum LeaseCommand {
    Status,
    Promote,
    Recover(Option<f64>),
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    if matches!(arguments, [flag] if flag == "--help" || flag == "-h")
        || matches!(arguments, [verb, flag] if matches!(verb.as_str(), "status" | "promote" | "recover") && (flag == "--help" || flag == "-h"))
    {
        return OperatorOutput {
            stdout: USAGE.into(),
            ..OperatorOutput::default()
        };
    }
    execute(arguments, context)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

fn parse(arguments: &[String]) -> Result<(LeaseCommand, bool), CommandError> {
    let usage = || CommandError::usage(USAGE.trim_end());
    let (verb, rest) = arguments.split_first().ok_or_else(usage)?;
    let mut options = rest.iter().map(String::as_str);
    let mut confirmed = false;
    let mut json_format = false;
    let mut stale_after = None;
    while let Some(option) = options.next() {
        match option {
            "--json" if !json_format => json_format = true,
            "--yes" if verb == "recover" && !confirmed => confirmed = true,
            "--stale-after" if verb == "recover" && stale_after.is_none() => {
                let seconds = options
                    .next()
                    .and_then(|word| word.parse::<f64>().ok())
                    .filter(|&seconds| seconds > 0.0 && seconds <= 86_400.0)
                    .ok_or_else(|| {
                        CommandError::usage(
                            "--stale-after requires seconds greater than 0 and at most 86400",
                        )
                    })?;
                stale_after = Some(seconds);
            }
            _ => return Err(usage()),
        }
    }
    let command = match verb.as_str() {
        "status" => LeaseCommand::Status,
        "promote" => LeaseCommand::Promote,
        "recover" if confirmed => LeaseCommand::Recover(stale_after),
        "recover" => return Err(CommandError::usage("lease recover requires --yes")),
        _ => return Err(usage()),
    };
    Ok((command, json_format))
}

async fn execute(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let (command, json_format) = parse(arguments)?;
    let client = context.client()?;
    let result = request(&client, command).await?;
    let stdout = match command {
        LeaseCommand::Status if json_format => return OperatorOutput::json(&result),
        LeaseCommand::Status => render_status(&result),
        LeaseCommand::Promote if result["promoting"] == true => "promoting daemon\n".into(),
        LeaseCommand::Promote if result["mode"] == "active" && result["promoting"] == false => {
            "daemon is already active\n".into()
        }
        LeaseCommand::Recover(_) if result["recovered"] == true && result["promoting"] == true => {
            "recovered stale lease; promoting daemon\n".into()
        }
        _ => return Err(unknown_outcome("unexpected lease response")),
    };
    if json_format {
        return OperatorOutput::json(&result);
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn request(client: &OperatorClient, command: LeaseCommand) -> Result<Value, CommandError> {
    let (method, verb, stale_after) = match command {
        LeaseCommand::Status => (Method::GET, "status", None),
        LeaseCommand::Promote => (Method::POST, "promote", None),
        LeaseCommand::Recover(seconds) => (
            Method::POST,
            "recover",
            seconds.map(|value| value.to_string()),
        ),
    };
    let path = ["api", "admin", "lease", verb];
    let query = stale_after
        .as_deref()
        .map(|value| [("stale_after_seconds", value)]);
    let mutation = method == Method::POST;
    let reply = client
        .request(
            method,
            &path,
            query.as_ref().map_or(&[], |params| params.as_slice()),
            None,
            None,
        )
        .await
        .map_err(|error| {
            if mutation {
                unknown_outcome(&error.message)
            } else {
                error
            }
        })?;
    if reply.status.is_server_error() {
        let message = status_error(reply.status);
        return Err(if mutation {
            unknown_outcome(&message)
        } else {
            CommandError { code: 1, message }
        });
    }
    if mutation && reply.status.is_success() && reply.body.is_none() {
        return Err(unknown_outcome("could not read lease response"));
    }
    reply.into_json()
}

fn render_status(value: &Value) -> String {
    let mut output = String::new();
    for key in [
        "mode",
        "held",
        "owner_pid",
        "owner_application_name",
        "heartbeat_age_seconds",
    ] {
        if let Some(field) = value.get(key) {
            let serialized = field.to_string();
            let text = field.as_str().unwrap_or(&serialized);
            let _ = writeln!(output, "{key}: {}", escape_terminal_text(text));
        }
    }
    output
}

fn unknown_outcome(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("{message}; outcome unknown; check lease status before retrying"),
    }
}
