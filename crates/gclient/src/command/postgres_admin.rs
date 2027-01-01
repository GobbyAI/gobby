//! `gobby postgres repair-code-index`, `scoped-roles` and `force-revoke-run`.
//!
//! `arguments` starts with the command's own word.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;
use uuid::Uuid;

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::CommandError;

const GROUP_USAGE: &str = "gobby postgres [OPTIONS] COMMAND [ARGS]...";
const GROUP_HELP: &str = "Usage: gobby postgres [OPTIONS] COMMAND [ARGS]...\n\n\
  \x20\x20Manage the local PostgreSQL hub database.\n\n\
  Options:\n\
  \x20\x20--help  Show this message and exit.\n\n\
  Commands:\n\
  \x20\x20backup             Create a verified logical PostgreSQL backup.\n\
  \x20\x20force-revoke-run   Force-revoke every scoped role for one managed...\n\
  \x20\x20install            Install or configure PostgreSQL.\n\
  \x20\x20repair-code-index  Verify and selectively rebuild damaged code-index...\n\
  \x20\x20restore            Restore a verified PostgreSQL backup into the...\n\
  \x20\x20scoped-roles       List active run-scoped PostgreSQL roles without...\n\
  \x20\x20status             Show PostgreSQL health, extension, and ownership...\n";

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let arguments = arguments.to_vec();
    let context = context.clone();
    tokio::task::spawn_blocking(move || {
        run_with(
            &arguments,
            || gobby_core::activation::refusal("postgres", false),
            confirm,
            |args| {
                capture_native(
                    context.gdaemon()?.path(),
                    context.config_path.as_deref(),
                    args,
                )
            },
        )
    })
    .await
    .unwrap_or_else(|_| failure("PostgreSQL administration could not run"))
}

fn run_with(
    arguments: &[String],
    refusal: impl FnOnce() -> Option<&'static str>,
    confirm: impl FnOnce(&str) -> Result<bool, CommandError>,
    mut launch: impl FnMut(&[&str]) -> Result<OperatorOutput, CommandError>,
) -> OperatorOutput {
    run_checked(arguments, refusal, confirm, &mut launch).unwrap_or_else(OperatorOutput::from_error)
}

fn run_checked(
    arguments: &[String],
    refusal: impl FnOnce() -> Option<&'static str>,
    confirm: impl FnOnce(&str) -> Result<bool, CommandError>,
    launch: &mut impl FnMut(&[&str]) -> Result<OperatorOutput, CommandError>,
) -> Result<OperatorOutput, CommandError> {
    let Some((verb, rest)) = arguments.split_first() else {
        return Ok(OperatorOutput {
            exit: 2,
            stderr: GROUP_HELP.into(),
            ..OperatorOutput::default()
        });
    };
    let verb = verb.as_str();
    if verb == "--help" {
        return Ok(text(GROUP_HELP));
    }
    let command = format!("gobby postgres {verb}");
    let usage = match verb {
        "repair-code-index" | "scoped-roles" => format!("{command} [OPTIONS]"),
        "force-revoke-run" => format!("{command} [OPTIONS] MANAGED_EXECUTION_ID"),
        unknown => {
            return Err(usage_error(
                GROUP_USAGE,
                "gobby postgres",
                &format!("No such command {}.", python_repr(unknown)),
            ))
        }
    };

    let mut as_json = false;
    let mut release = false;
    let mut yes = false;
    let mut position = None;
    let mut options = true;
    for argument in rest.iter().map(String::as_str) {
        match argument {
            "--" if options => options = false,
            "--help" if options => return Ok(text(&subcommand_help(verb, &usage))),
            "--json" if options && verb != "force-revoke-run" => as_json = true,
            "--release" if options && verb == "force-revoke-run" => release = true,
            "--yes" if options && verb == "force-revoke-run" => yes = true,
            option if options && option.starts_with('-') => {
                return Err(unknown_option(&usage, &command, option))
            }
            value if verb == "force-revoke-run" && position.is_none() => position = Some(value),
            value => {
                return Err(usage_error(
                    &usage,
                    &command,
                    &format!("Got unexpected extra argument ({value})"),
                ))
            }
        }
    }
    let execution = if verb == "force-revoke-run" {
        let value = position.ok_or_else(|| {
            usage_error(&usage, &command, "Missing argument 'MANAGED_EXECUTION_ID'.")
        })?;
        Some(
            Uuid::parse_str(value)
                .map_err(|_| {
                    usage_error(
                        &usage,
                        &command,
                        &format!(
                            "Invalid value for 'MANAGED_EXECUTION_ID': {} is not a valid UUID.",
                            python_repr(value)
                        ),
                    )
                })?
                .to_string(),
        )
    } else {
        None
    };

    if let Some(reason) = refusal() {
        return Ok(failure(reason));
    }
    let mut argv = vec!["postgres-admin", verb];
    if let Some(execution) = execution.as_deref() {
        let action = if release {
            "Release operator revocation for"
        } else {
            "Force-revoke"
        };
        if !yes && !confirm(&format!("{action} managed execution {execution}?"))? {
            return Ok(text("Aborted.\n"));
        }
        argv.push(execution);
        if release {
            argv.push("--release");
        }
    }
    let reply = launch(&argv)?;
    let value = serde_json::from_str::<Value>(&reply.stdout).ok();
    if reply.exit != 0 {
        let message = match value.as_ref().and_then(|value| value["error"].as_str()) {
            Some("postgres_unavailable") => {
                "PostgreSQL administration could not connect to the hub"
            }
            Some("spawned_agent_refused") => {
                "spawned_agent_refused: PostgreSQL administration requires operator admission"
            }
            _ => "PostgreSQL administration failed",
        };
        return Ok(failure(message));
    }
    let Some(mut value) = value else {
        return Ok(failure(
            "PostgreSQL administration returned an invalid response",
        ));
    };
    match verb {
        "repair-code-index" => render_repair(value, as_json),
        "scoped-roles" if as_json && value.is_array() => {
            value.sort_all_objects();
            OperatorOutput::json(&value)
        }
        "scoped-roles" => Ok(render_roles(&value)),
        _ => Ok(render_revocation(&value, release)),
    }
}

fn render_repair(mut value: Value, as_json: bool) -> Result<OperatorOutput, CommandError> {
    let (Some(healthy), Some(indexes)) = (value["healthy"].as_bool(), value["indexes"].as_array())
    else {
        return Ok(failure(
            "PostgreSQL administration returned an invalid repair report",
        ));
    };
    let mut output = if as_json {
        value.sort_all_objects();
        OperatorOutput::json(&value)?
    } else {
        let mut stdout = format!(
            "  BM25:     {}\n",
            if healthy { "healthy" } else { "degraded" }
        );
        for index in indexes {
            let name = index["name"].as_str().unwrap_or("unknown index");
            let state = index["state"].as_str().unwrap_or("unknown");
            stdout.push_str(&format!("    {name}: {state}\n"));
            if let Some(error) = index["error"].as_str() {
                stdout.push_str(&format!("      Error: {error}\n"));
            }
        }
        if !healthy {
            stdout.push_str("    Repair: gobby postgres repair-code-index\n");
        }
        text(&stdout)
    };
    output.exit = i32::from(!healthy);
    Ok(output)
}

fn render_roles(value: &Value) -> OperatorOutput {
    let Some(roles) = value.as_array() else {
        return failure("PostgreSQL administration returned invalid scoped roles");
    };
    if roles.is_empty() {
        return text("No active scoped roles.\n");
    }
    let mut stdout = String::new();
    for role in roles {
        let (Some(id), Some(kind), Some(project), Some(expiry), Some(sessions)) = (
            role["managed_execution_id"].as_str(),
            role["owner_kind"].as_str(),
            role["project_id"].as_str(),
            role["expires_at"].as_str(),
            role["active_sessions"].as_u64(),
        ) else {
            return failure("PostgreSQL administration returned invalid scoped roles");
        };
        stdout.push_str(&format!(
            "{id} {kind} project={project} expires={expiry} sessions={sessions}\n"
        ));
    }
    text(&stdout)
}

fn render_revocation(value: &Value, release: bool) -> OperatorOutput {
    if release {
        return match value["released"].as_bool() {
            Some(true) => text("Released operator revocation; the run may re-handshake.\n"),
            Some(false) => text("No operator revocation is recorded.\n"),
            None => failure("PostgreSQL administration returned an invalid release response"),
        };
    }
    if value["completed"] == false {
        return failure(
            "Scoped-role revocation is pending retry; no credential material was displayed",
        );
    }
    match (
        value["completed"].as_bool(),
        value["revoked_count"].as_u64(),
    ) {
        (Some(true), Some(count)) => {
            let noun = if count == 1 { "role" } else { "roles" };
            text(&format!("Revoked {count} scoped {noun}.\n"))
        }
        _ => failure("PostgreSQL administration returned an invalid revocation response"),
    }
}

fn subcommand_help(verb: &str, usage: &str) -> String {
    let (description, options) = match verb {
        "repair-code-index" => ("Verify and selectively rebuild damaged code-index BM25 indexes.", "  --json  Emit the repair payload as JSON on stdout.\n  --help  Show this message and exit."),
        "scoped-roles" => ("List active run-scoped PostgreSQL roles without credential material.", "  --json  Emit structured role metadata.\n  --help  Show this message and exit."),
        _ => ("Force-revoke every scoped role for one managed execution.", "  --release  Allow this execution to re-handshake again.\n  --yes      Revoke without an interactive confirmation.\n  --help     Show this message and exit."),
    };
    format!("Usage: {usage}\n\n  {description}\n\nOptions:\n{options}\n")
}

fn confirm(question: &str) -> Result<bool, CommandError> {
    let failed = |_| CommandError {
        code: 1,
        message: "Aborted!".into(),
    };
    loop {
        print!("{question} [y/N]: ");
        io::stdout().flush().map_err(failed)?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).map_err(failed)? == 0 {
            return Err(CommandError {
                code: 1,
                message: "Aborted!".into(),
            });
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "" | "n" | "no" => return Ok(false),
            _ => println!("Error: invalid input"),
        }
    }
}

pub(super) fn capture_native(
    path: &Path,
    config_path: Option<&Path>,
    arguments: &[&str],
) -> Result<OperatorOutput, CommandError> {
    let mut command = Command::new(path);
    super::gdaemon_exec::set_config_path(&mut command, config_path);
    let output = command
        .args(arguments)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| CommandError::connection("Error: gdaemon could not run"))?;
    Ok(OperatorOutput {
        exit: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        ..OperatorOutput::default()
    })
}

pub(super) fn text(output: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: output.into(),
        ..OperatorOutput::default()
    }
}

pub(super) fn failure(message: &str) -> OperatorOutput {
    OperatorOutput::from_error(CommandError {
        code: 1,
        message: format!("Error: {message}"),
    })
}

pub(super) fn unknown_option(usage: &str, command: &str, option: &str) -> CommandError {
    usage_error(
        usage,
        command,
        &format!("No such option {}.", python_repr(option)),
    )
}

pub(super) fn usage_error(usage: &str, command: &str, message: &str) -> CommandError {
    CommandError::usage(format!(
        "Usage: {usage}\nTry '{command} --help' for help.\n\nError: {message}"
    ))
}

#[cfg(test)]
mod tests;
