//! Dormant operator project reads.

use std::fmt::Write as _;

use reqwest::Method;
use serde_json::{json, Value};

use super::{OperatorClient, OperatorOutput};
use crate::command::CommandError;

const GROUP_USAGE: &str = "Usage: gobby projects [OPTIONS] COMMAND [ARGS]...\n";
const GROUP_HELP: &str = "
  Manage Gobby projects.

Options:
  --help  Show this message and exit.

Commands:
  delete                Soft-delete a project.
  list                  List all known projects.
  purge                 Permanently purge a project through the running...
  rebind                Rebind this machine's checkout for PROJECT_REF to...
  refresh-verification  Refresh .gobby/project.json verification commands.
  rename                Rename a project.
  repair                Repair checkout/marker drift from the current...
  show                  Show details for a project.
";
const LIST_USAGE: &str = "Usage: gobby projects list [OPTIONS]\n";
const LIST_HELP: &str = "
  List all known projects.

Options:
  --json  Output as JSON
  --all   Include system projects (prefixed with _)
  --help  Show this message and exit.
";
const SHOW_USAGE: &str = "Usage: gobby projects show [OPTIONS] PROJECT_REF\n";
const SHOW_HELP: &str = "
  Show details for a project.

  PROJECT_REF can be a project name or UUID.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
";

/// Run the dormant projects group using arguments after `projects`.
pub async fn run(arguments: &[String], client: &OperatorClient) -> OperatorOutput {
    let Some((verb, rest)) = arguments.split_first() else {
        return OperatorOutput {
            exit: 2,
            stderr: format!("{GROUP_USAGE}{GROUP_HELP}"),
            ..OperatorOutput::default()
        };
    };
    let result = match verb.as_str() {
        "--help" => return help(GROUP_USAGE, GROUP_HELP),
        "list" => list(rest, client).await,
        "show" => show(rest, client).await,
        option if option.starts_with('-') => return no_such_option(GROUP_USAGE, "", option),
        name => return usage_error(GROUP_USAGE, "", &format!("No such command '{name}'.")),
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn list(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &["--json", "--all"], LIST_USAGE, " list") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(LIST_USAGE, LIST_HELP));
    }
    if !parsed.positions.is_empty() {
        return Ok(extra_arguments(LIST_USAGE, " list", &parsed.positions));
    }
    let mut rows = projects(client).await?;
    if !parsed.has("--all") {
        rows.retain(|row| {
            row.get("name")
                .and_then(Value::as_str)
                .is_none_or(|name| !name.starts_with('_'))
        });
    }
    if parsed.has("--json") {
        let rows = rows.iter().map(project).collect::<Result<Vec<_>, _>>()?;
        return OperatorOutput::json(&Value::Array(rows));
    }
    let mut stdout = if rows.is_empty() {
        "No projects found.\nUse 'gobby init' in a project directory to register it.\n".to_owned()
    } else {
        format!("Found {} project(s):\n\n", rows.len())
    };
    for row in &rows {
        let id = text(row, "id")?;
        let _ = write!(
            stdout,
            "  {:<20} {}",
            text(row, "name")?,
            id.get(..12).unwrap_or(id)
        );
        if let Some(root) = checkout_root(row)? {
            let _ = write!(stdout, "  {root}");
        }
        stdout.push('\n');
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn show(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &["--json"], SHOW_USAGE, " show") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(SHOW_USAGE, SHOW_HELP));
    }
    let Some((reference, extra)) = parsed.positions.split_first() else {
        return Ok(usage_error(
            SHOW_USAGE,
            " show",
            "Missing argument 'PROJECT_REF'.",
        ));
    };
    if !extra.is_empty() {
        return Ok(extra_arguments(SHOW_USAGE, " show", extra));
    }
    let rows = projects(client).await?;
    let matches = |key: &str| {
        rows.iter()
            .find(|row| row.get(key).and_then(Value::as_str) == Some(*reference))
    };
    let Some(row) = matches("id").or_else(|| matches("name")) else {
        return Ok(OperatorOutput {
            exit: 1,
            stderr: format!("Project not found: {reference}\n"),
            ..OperatorOutput::default()
        });
    };
    if parsed.has("--json") {
        return OperatorOutput::json(&project(row)?);
    }
    let mut stdout = format!(
        "Project: {}\n  ID: {}\n",
        text(row, "name")?,
        text(row, "id")?
    );
    if let Some(root) = checkout_root(row)? {
        let _ = writeln!(stdout, "  Checkout: {root}");
    }
    let _ = writeln!(stdout, "  Created: {}", text(row, "created_at")?);
    let _ = writeln!(stdout, "  Updated: {}", text(row, "updated_at")?);
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

async fn projects(client: &OperatorClient) -> Result<Vec<Value>, CommandError> {
    let reply = client
        .request(Method::GET, &["api", "projects"], &[], None, None)
        .await?;
    match reply.into_json()? {
        Value::Array(rows) => Ok(rows),
        _ => Err(CommandError::connection(
            "daemon returned an invalid project list",
        )),
    }
}

/// The project keys the CLI prints; the daemon's other fields stay out of the output.
fn project(row: &Value) -> Result<Value, CommandError> {
    let mut printed = json!({
        "id": text(row, "id")?,
        "name": text(row, "name")?,
        "created_at": text(row, "created_at")?,
        "updated_at": text(row, "updated_at")?,
    });
    if let Some(deleted_at) = row.get("deleted_at").and_then(Value::as_str) {
        printed["deleted_at"] = json!(deleted_at);
    }
    printed["checkout"] = match checkout_root(row)? {
        Some(root) => {
            json!({"machine_id": text(&row["checkout"], "machine_id")?, "root_path": root})
        }
        None => Value::Null,
    };
    Ok(printed)
}

fn checkout_root(row: &Value) -> Result<Option<&str>, CommandError> {
    row.get("checkout")
        .filter(|checkout| !checkout.is_null())
        .map(|checkout| text(checkout, "root_path"))
        .transpose()
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CommandError::connection(format!("daemon returned a project without {key}")))
}

struct Arguments<'a> {
    switches: Vec<&'a str>,
    positions: Vec<&'a str>,
}

impl<'a> Arguments<'a> {
    fn parse(
        arguments: &'a [String],
        known: &[&str],
        usage: &str,
        verb: &str,
    ) -> Result<Self, OperatorOutput> {
        let mut parsed = Self {
            switches: Vec::new(),
            positions: Vec::new(),
        };
        let mut arguments = arguments.iter().map(String::as_str);
        while let Some(argument) = arguments.next() {
            if argument == "--" {
                parsed.positions.extend(arguments.by_ref());
            } else if argument == "-" || !argument.starts_with('-') {
                parsed.positions.push(argument);
            } else if argument == "--help" || known.contains(&argument) {
                parsed.switches.push(argument);
            } else {
                return Err(no_such_option(usage, verb, argument));
            }
        }
        Ok(parsed)
    }

    fn has(&self, switch: &str) -> bool {
        self.switches.contains(&switch)
    }
}

fn help(usage: &str, body: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: format!("{usage}{body}"),
        ..OperatorOutput::default()
    }
}

fn no_such_option(usage: &str, verb: &str, option: &str) -> OperatorOutput {
    usage_error(usage, verb, &format!("No such option '{option}'."))
}

fn extra_arguments(usage: &str, verb: &str, extra: &[&str]) -> OperatorOutput {
    let noun = if extra.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    let extra = extra.join(" ");
    usage_error(
        usage,
        verb,
        &format!("Got unexpected extra {noun} ({extra})"),
    )
}

fn usage_error(usage: &str, verb: &str, message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("{usage}Try 'gobby projects{verb} --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}
