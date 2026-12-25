//! Dormant `tasks doctor` (`cli/tasks/main.py` `doctor_cmd`): one call to the native
//! `doctor_tasks` tool, rendered as Python renders `TaskValidator.validate_all`.

use std::borrow::Cow;

use reqwest::Method;
use serde_json::{json, Map, Value};

use super::listing::{click_error, split_option};
use super::{escape_terminal_text, server_error, OperatorClient, OperatorOutput};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const DOCTOR_TOOL: &[&str] = &["api", "mcp", "gobby-tasks-ops", "tools", "doctor_tasks"];
const SECTIONS: [&str; 3] = ["orphan_dependencies", "invalid_projects", "cycles"];

pub(super) async fn run(arguments: &[String], client: &OperatorClient) -> OperatorOutput {
    if let Err(output) = parse(arguments) {
        return output;
    }
    doctor(client).await.unwrap_or_else(|mut error| {
        error.message = escape_terminal_text(&error.message).into_owned();
        OperatorOutput::from_error(error)
    })
}

fn parse(arguments: &[String]) -> Result<(), OperatorOutput> {
    let mut positionals = Vec::new();
    let mut only_positionals = false;
    for argument in arguments.iter().map(String::as_str) {
        if only_positionals || argument == "-" || !argument.starts_with('-') {
            positionals.push(argument);
            continue;
        }
        if argument == "--" {
            only_positionals = true;
            continue;
        }
        let (flag, attached) = split_option(argument);
        match flag {
            "--help" if attached.is_some() => {
                return Err(click_error("Option '--help' does not take a value."));
            }
            "--help" => return Err(help()),
            _ => {
                let long_options = &["--help"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
        }
    }
    match positionals.as_slice() {
        [] => Ok(()),
        [extra] => Err(usage(&format!("Got unexpected extra argument ({extra})"))),
        extras => Err(usage(&format!(
            "Got unexpected extra arguments ({})",
            extras.join(" ")
        ))),
    }
}

fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby tasks doctor [OPTIONS]\nTry 'gobby tasks doctor --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn help() -> OperatorOutput {
    OperatorOutput {
        stdout: concat!(
            "Usage: gobby tasks doctor [OPTIONS]\n\n",
            "  Validate task data integrity.\n\n",
            "Options:\n",
            "  --help  Show this message and exit.\n",
        )
        .to_owned(),
        ..OperatorOutput::default()
    }
}

async fn doctor(client: &OperatorClient) -> Result<OperatorOutput, CommandError> {
    let reply = client
        .request(Method::POST, DOCTOR_TOOL, &[], None, Some(&json!({})))
        .await?;
    server_error(&reply)?;
    let reply = reply.into_json()?;
    let report = report(&reply)?;
    render(report).ok_or_else(invalid)
}

/// The route wraps a clean report as `{success: true, result: {...}}` and keeps an
/// unclean one at the top level beside `success: false`. A `success: false` reply with
/// none of the sections is a refusal.
fn report(reply: &Value) -> Result<&Map<String, Value>, CommandError> {
    let clean = match reply.get("success") {
        Some(Value::Bool(clean)) => *clean,
        _ => return Err(invalid()),
    };
    let report = if clean {
        reply.get("result").and_then(Value::as_object)
    } else {
        reply.as_object()
    }
    .ok_or_else(invalid)?;
    if !clean
        && SECTIONS
            .iter()
            .all(|section| !report.contains_key(*section))
    {
        return Err(refusal(reply));
    }
    let mut empty = true;
    for section in SECTIONS {
        let rows = report
            .get(section)
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        empty &= rows.is_empty();
    }
    // `success` is exactly "no issues", so a disagreement is a malformed reply.
    if empty != clean {
        return Err(invalid());
    }
    Ok(report)
}

/// Every row is read before anything is written, so a malformed row prints nothing.
fn render(report: &Map<String, Value>) -> Option<OperatorOutput> {
    let rows = |section: &str| report.get(section)?.as_array().map(Vec::as_slice);
    let (orphans, invalid_projects, cycles) = (
        rows("orphan_dependencies")?,
        rows("invalid_projects")?,
        rows("cycles")?,
    );
    let mut stdout = String::new();
    let mut stderr = String::new();

    section(
        &mut stdout,
        &mut stderr,
        orphans,
        ("orphan dependencies", "orphan dependencies"),
        |row| {
            Some(format!(
                "Dependency {}: {} -> {}",
                field(row, "id")?,
                field(row, "task_id")?,
                field(row, "depends_on")?
            ))
        },
    )?;
    section(
        &mut stdout,
        &mut stderr,
        invalid_projects,
        ("tasks with invalid projects", "invalid projects"),
        |row| {
            Some(format!(
                "Task {}: {} (Project ID: {})",
                field(row, "id")?,
                field(row, "title")?,
                field(row, "project_id")?
            ))
        },
    )?;
    section(
        &mut stdout,
        &mut stderr,
        cycles,
        ("dependency cycles", "dependency cycles"),
        |cycle| {
            let members = cycle
                .as_array()?
                .iter()
                .map(|member| member.as_str().map(escape_terminal_text))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("Cycle: {}", members.join(" -> ")))
        },
    )?;

    let issues = !(orphans.is_empty() && invalid_projects.is_empty() && cycles.is_empty());
    if issues {
        stdout.push_str("\nIssues found. Run 'gobby tasks clean' to fix fixable issues.\n");
    }
    Some(OperatorOutput {
        exit: i32::from(issues),
        stdout,
        stderr,
    })
}

/// Python's wording: `Found N <found>:` then one indented line per row on stderr, or
/// `\u{2713} No <none>` on stdout.
fn section(
    stdout: &mut String,
    stderr: &mut String,
    rows: &[Value],
    (found, none): (&str, &str),
    line: impl Fn(&Value) -> Option<String>,
) -> Option<()> {
    if rows.is_empty() {
        stdout.push_str(&format!("\u{2713} No {none}\n"));
        return Some(());
    }
    stderr.push_str(&format!("Found {} {found}:\n", rows.len()));
    for row in rows {
        stderr.push_str(&format!("  {}\n", line(row)?));
    }
    Some(())
}

/// A row value printed as Python's f-string prints it; anything but a scalar is malformed.
fn field<'a>(row: &'a Value, key: &str) -> Option<Cow<'a, str>> {
    match row.as_object()?.get(key)? {
        Value::String(text) => Some(escape_terminal_text(text)),
        Value::Number(number) => Some(Cow::Owned(number.to_string())),
        Value::Bool(true) => Some(Cow::Borrowed("True")),
        Value::Bool(false) => Some(Cow::Borrowed("False")),
        Value::Null => Some(Cow::Borrowed("None")),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn refusal(reply: &Value) -> CommandError {
    CommandError {
        code: 1,
        message: reply["error"]
            .as_str()
            .unwrap_or("task doctor failed")
            .to_owned(),
    }
}

fn invalid() -> CommandError {
    CommandError::connection("invalid task doctor response")
}
