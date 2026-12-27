//! `gobby health`: one line on whether the daemon answers.

use std::fmt::Write as _;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

use super::daemon_probe::{BackendNotice, HEALTH_PATH};
use super::operator::{escape_terminal_text, probe::Probe, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

#[cfg(test)]
mod tests;

const USAGE: &str = "Usage: gobby health [OPTIONS]\n";

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    match arguments.first().map(String::as_str) {
        None => match context.client() {
            Ok(client) => report(&client).await,
            Err(error) => OperatorOutput::from_error(error),
        },
        Some("--help") => OperatorOutput {
            stdout: format!(
                "{USAGE}\n  Quick one-line daemon health check.\n\nOptions:\n  --help  Show this message and exit.\n"
            ),
            ..OperatorOutput::default()
        },
        Some(argument) => {
            let message = if argument.starts_with('-') {
                let option = argument.split_once('=').map_or(argument, |(name, _)| name);
                format!("No such option {}.", python_repr(option))
            } else {
                let values = arguments.join(" ");
                let suffix = if arguments.len() == 1 { "" } else { "s" };
                format!(
                    "Got unexpected extra argument{suffix} ({})",
                    escape_terminal_text(&values)
                )
            };
            OperatorOutput {
                exit: 2,
                stderr: format!("{USAGE}Try 'gobby health --help' for help.\n\nError: {message}\n"),
                ..OperatorOutput::default()
            }
        }
    }
}

async fn report(client: &OperatorClient) -> OperatorOutput {
    let message = match client.probe(HEALTH_PATH, Duration::from_secs(2)).await {
        Probe::Answered { status, body } => return health_output(status, body.as_ref()),
        Probe::Refused => "Gobby daemon: not running\n",
        Probe::Unanswered(_) => "Gobby daemon: not responding\n",
    };
    OperatorOutput {
        exit: 1,
        stdout: message.into(),
        ..OperatorOutput::default()
    }
}

fn health_output(status: StatusCode, payload: Option<&Value>) -> OperatorOutput {
    let mut output = OperatorOutput {
        exit: 1,
        ..OperatorOutput::default()
    };
    let admission = payload
        .filter(|body| {
            status == StatusCode::OK
                || (status == StatusCode::SERVICE_UNAVAILABLE
                    && body["status"].as_str() == Some("unavailable"))
        })
        .and_then(admission_status_line);
    if let Some(admission) = admission {
        output.stdout.push_str(&admission);
    }
    match status {
        StatusCode::UNAUTHORIZED => output
            .stdout
            .push_str("Gobby daemon: authentication failed\n"),
        StatusCode::OK => match payload.and_then(|body| body["status"].as_str()) {
            Some("ok") => {
                output.exit = 0;
                output
                    .stdout
                    .push_str("Gobby daemon: healthy (daemon API)\n");
            }
            Some("degraded") => {
                output.stdout.push_str("Gobby daemon: degraded\n");
                if let Some(body) = payload {
                    write_degraded_details(body, &mut output.stdout);
                }
            }
            _ => output
                .stdout
                .push_str("Gobby daemon: invalid health response\n"),
        },
        _ => {
            let refusal = if status == StatusCode::SERVICE_UNAVAILABLE {
                payload
                    .and_then(BackendNotice::from_body)
                    .and_then(|backend| backend.health_refusal())
            } else {
                None
            };
            let detail = refusal.unwrap_or_else(|| format!("unhealthy (HTTP {})", status.as_u16()));
            let _ = writeln!(output.stdout, "Gobby daemon: {detail}");
        }
    }
    output
}

fn admission_status_line(payload: &Value) -> Option<String> {
    let admission = &payload["gdaemon"]["admission"];
    let state = escape_terminal_text(admission["state"].as_str()?);
    let generation = admission["generation"].as_u64()?;
    let incomplete = admission["incomplete_generations"].as_u64()?;
    let mut line =
        format!("  Worker admission {state} (generation {generation}, {incomplete} incomplete)");
    if let Some(slot) = admission["failing_slot"].as_str() {
        let _ = write!(line, ", failing slot {}", escape_terminal_text(slot));
    }
    line.push('\n');
    Some(line)
}

fn write_degraded_details(payload: &Value, stdout: &mut String) {
    if let Some(services) = payload["degraded_services"].as_array() {
        let names = services
            .iter()
            .map(|service| service.as_str().map(escape_terminal_text))
            .collect::<Option<Vec<_>>>();
        if let Some(names) = names.filter(|names| !names.is_empty()) {
            let _ = writeln!(stdout, "  Degraded services: {}", names.join(", "));
        }
    }
    for key in ["state", "detail"] {
        if let Some(value) = payload["hook_runtime"][key].as_str() {
            let _ = writeln!(
                stdout,
                "  Hook runtime {key}: {}",
                escape_terminal_text(value)
            );
        }
    }
}
