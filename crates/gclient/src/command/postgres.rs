//! `gobby postgres`: the group's help and usage errors, `install` and `status`.
//!
//! `backup` and `restore` reach `postgres_backup`, and the administration commands reach
//! `postgres_admin`. In all three modules `arguments` starts with the command's own word.

use serde_json::Value;

use super::install_assets;
use super::operator::{escape_terminal_multiline, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

const HELP: &str = "\
Usage: gobby postgres [OPTIONS] COMMAND [ARGS]...

  Manage the local PostgreSQL hub database.

Options:
  --help  Show this message and exit.

Commands:
  backup             Create a verified logical PostgreSQL backup.
  force-revoke-run   Force-revoke every scoped role for one managed...
  install            Install or configure PostgreSQL.
  repair-code-index  Verify and selectively rebuild damaged code-index...
  restore            Restore a verified PostgreSQL backup into the...
  scoped-roles       List active run-scoped PostgreSQL roles without...
  status             Show PostgreSQL health, extension, and ownership...
";

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let verb = match arguments.first().map(String::as_str) {
        None | Some("--help") => return stdout(HELP),
        Some(verb) => verb,
    };
    match verb {
        "install" => match &arguments[1..] {
            [] => install_assets::install(context, "postgres", None).await,
            [option] if option == "--help" => {
                subcommand_help("postgres", verb, "Install or configure PostgreSQL.", "")
            }
            [option, ..] => unexpected("postgres", verb, option),
        },
        "status" => match &arguments[1..] {
            [option] if option == "--help" => subcommand_help(
                "postgres",
                verb,
                "Show PostgreSQL health, extension, and ownership details.",
                "  --json  Output as JSON.\n",
            ),
            options if options.iter().all(|option| option == "--json") => {
                let json = !options.is_empty();
                match install_assets::status(context, "postgres").await {
                    Ok(value) if json => {
                        OperatorOutput::json(&value).unwrap_or_else(OperatorOutput::from_error)
                    }
                    Ok(value) => stdout(render(&value)),
                    Err(output) => output,
                }
            }
            options => unexpected(
                "postgres",
                verb,
                options
                    .iter()
                    .find(|option| *option != "--json")
                    .map_or("", String::as_str),
            ),
        },
        _ => usage_error(
            "postgres",
            None,
            &format!("No such command {}.", python_repr(verb)),
        ),
    }
}

fn render(value: &Value) -> String {
    let host = value["dsn_host"].as_str().unwrap_or("unknown");
    let database = value["dsn_db"].as_str().unwrap_or("unknown");
    let health = yes_no(value["healthy"].as_bool().unwrap_or(false));
    let mut output =
        format!("Host:        {host}\nDatabase:    {database}\nHealthy:     {health}\n");
    for extension in ["pg_search:", "pgaudit:", "pgcrypto:"] {
        let present = yes_no(
            value["extensions"][extension.trim_end_matches(':')]
                .as_bool()
                .unwrap_or(false),
        );
        output.push_str(&format!("{extension:<13}{present}\n"));
    }
    if value["ownership"].is_object() {
        let status = if value["ownership"]["sentinel_present"] == true {
            "present"
        } else {
            "missing"
        };
        output.push_str(&format!("Ownership:   {status}\n"));
    }
    let index = &value["code_index"];
    if index.is_object() {
        render_code_index(index, &mut output);
    }
    if let Some(error) = value["error"].as_str() {
        output.push_str(&format!("Error:       {error}\n"));
    }
    escape_terminal_multiline(&output).into_owned()
}

fn render_code_index(index: &Value, output: &mut String) {
    let healthy = index["healthy"] == true;
    let status = if healthy { "healthy" } else { "degraded" };
    output.push_str(&format!("Code index:  {status}\n"));
    for item in index["indexes"].as_array().into_iter().flatten() {
        let name = item["name"].as_str().unwrap_or("unknown");
        let state = item["state"].as_str().unwrap_or("unknown");
        let suffix = if item["repaired"] == true {
            " (repaired)"
        } else {
            ""
        };
        output.push_str(&format!("  {name}: {state}{suffix}\n"));
        if let Some(error) = item["error"].as_str() {
            output.push_str(&format!("    Error: {error}\n"));
        }
    }
    if !healthy {
        let command = index["repair_command"]
            .as_str()
            .unwrap_or("gobby postgres repair-code-index");
        output.push_str(&format!("  Repair: {command}\n"));
    }
}

pub(super) fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

pub(super) fn stdout(text: impl Into<String>) -> OperatorOutput {
    OperatorOutput {
        stdout: text.into(),
        ..OperatorOutput::default()
    }
}

pub(super) fn subcommand_help(
    group: &str,
    verb: &str,
    description: &str,
    options: &str,
) -> OperatorOutput {
    stdout(format!("Usage: gobby {group} {verb} [OPTIONS]\n\n  {description}\n\nOptions:\n{options}  --help  Show this message and exit.\n"))
}

pub(super) fn unexpected(group: &str, verb: &str, argument: &str) -> OperatorOutput {
    let error = if argument.starts_with('-') {
        let option = argument.split_once('=').map_or(argument, |(name, _)| name);
        format!("No such option {}.", python_repr(option))
    } else {
        format!("Got unexpected extra argument ({})", python_repr(argument))
    };
    usage_error(group, Some(verb), &error)
}

pub(super) fn usage_error(group: &str, verb: Option<&str>, error: &str) -> OperatorOutput {
    let (command, suffix) = match verb {
        Some(verb) => (format!("gobby {group} {verb}"), ""),
        None => (format!("gobby {group}"), " COMMAND [ARGS]..."),
    };
    OperatorOutput {
        exit: 2,
        stderr: format!("Usage: {command} [OPTIONS]{suffix}\nTry '{command} --help' for help.\n\nError: {error}\n"),
        ..OperatorOutput::default()
    }
}

#[cfg(all(test, unix))]
mod tests;
