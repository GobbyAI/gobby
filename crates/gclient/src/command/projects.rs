//! Dormant operator project verbs.

use std::fmt::Write as _;
use std::path::Path;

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
const RENAME_USAGE: &str = "Usage: gobby projects rename [OPTIONS] PROJECT_REF NEW_NAME\n";
const RENAME_HELP: &str = "
  Rename a project.

  PROJECT_REF can be a project name or UUID.

Options:
  --help  Show this message and exit.
";
const DELETE_USAGE: &str = "Usage: gobby projects delete [OPTIONS] PROJECT_REF\n";
const DELETE_HELP: &str = "
  Soft-delete a project.

  The project is marked as deleted but data is preserved. Use --confirm=<name>
  to confirm.

Options:
  --confirm TEXT  Type the project name to confirm deletion  [required]
  --help          Show this message and exit.
";
/// Names that can be neither renamed, deleted nor taken. The daemon's PATCH does not check them.
const SYSTEM_NAMES: [&str; 5] = ["_orphaned", "_migrated", "_personal", "_global", "gobby"];
const MISSING_REFERENCE: &str = "Missing argument 'PROJECT_REF'.";

/// Run the dormant projects group using arguments after `projects`.
pub async fn run(
    arguments: &[String],
    _cwd: &Path,
    _gobby_home: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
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
        "rename" => rename(rest, client).await,
        "delete" => delete(rest, client).await,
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
        return Ok(usage_error(SHOW_USAGE, " show", MISSING_REFERENCE));
    };
    if !extra.is_empty() {
        return Ok(extra_arguments(SHOW_USAGE, " show", extra));
    }
    let rows = projects(client).await?;
    let row = resolve(&rows, reference)?;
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

/// Rename through the daemon. The checkout marker keeps the old name until the checkout next
/// registers.
async fn rename(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &[], RENAME_USAGE, " rename") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(RENAME_USAGE, RENAME_HELP));
    }
    let (reference, new_name) = match parsed.positions[..] {
        [] => return Ok(usage_error(RENAME_USAGE, " rename", MISSING_REFERENCE)),
        [_] => {
            return Ok(usage_error(
                RENAME_USAGE,
                " rename",
                "Missing argument 'NEW_NAME'.",
            ))
        }
        [reference, new_name] => (reference, new_name),
        [_, _, ref extra @ ..] => return Ok(extra_arguments(RENAME_USAGE, " rename", extra)),
    };
    let rows = projects(client).await?;
    let row = resolve(&rows, reference)?;
    let old_name = text(row, "name")?;
    if SYSTEM_NAMES.contains(&old_name) {
        return Err(refusal(format!(
            "Cannot rename protected project: {old_name}"
        )));
    }
    if SYSTEM_NAMES.contains(&new_name) {
        return Err(refusal(format!("Cannot use reserved name: {new_name}")));
    }
    if find(&rows, "name", new_name).is_some() {
        return Err(refusal(format!(
            "A project named '{new_name}' already exists."
        )));
    }
    client
        .request(
            Method::PATCH,
            &["api", "projects", text(row, "id")?],
            &[],
            None,
            Some(&json!({"name": new_name})),
        )
        .await?
        .into_json()?;
    Ok(OperatorOutput {
        stdout: format!(
            "Renamed '{old_name}' -> '{new_name}'\n\
             Note: Existing commits with [{old_name}-#N] won't auto-link to the new name.\n"
        ),
        ..OperatorOutput::default()
    })
}

async fn delete(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &["--confirm"], DELETE_USAGE, " delete") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(DELETE_USAGE, DELETE_HELP));
    }
    let Some((reference, extra)) = parsed.positions.split_first() else {
        return Ok(usage_error(DELETE_USAGE, " delete", MISSING_REFERENCE));
    };
    let Some(confirm) = parsed.confirm else {
        return Ok(usage_error(
            DELETE_USAGE,
            " delete",
            "Missing option '--confirm'.",
        ));
    };
    if !extra.is_empty() {
        return Ok(extra_arguments(DELETE_USAGE, " delete", extra));
    }
    let rows = projects(client).await?;
    let row = resolve(&rows, reference)?;
    let name = text(row, "name")?;
    if SYSTEM_NAMES.contains(&name) {
        return Err(refusal(format!("Cannot delete protected project: {name}")));
    }
    if confirm != name {
        return Err(refusal(format!(
            "Confirmation mismatch: expected '{name}', got '{confirm}'"
        )));
    }
    client
        .request(
            Method::DELETE,
            &["api", "projects", text(row, "id")?],
            &[],
            None,
            None,
        )
        .await?
        .into_json()?;
    Ok(OperatorOutput {
        stdout: format!("Deleted project: {name}\n"),
        ..OperatorOutput::default()
    })
}

fn refusal(message: String) -> CommandError {
    CommandError { code: 1, message }
}

fn find<'a>(rows: &'a [Value], key: &str, value: &str) -> Option<&'a Value> {
    rows.iter()
        .find(|row| row.get(key).and_then(Value::as_str) == Some(value))
}

fn resolve<'a>(rows: &'a [Value], reference: &str) -> Result<&'a Value, CommandError> {
    find(rows, "id", reference)
        .or_else(|| find(rows, "name", reference))
        .ok_or_else(|| refusal(format!("Project not found: {reference}")))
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
    confirm: Option<&'a str>,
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
            confirm: None,
        };
        let mut arguments = arguments.iter().map(String::as_str);
        while let Some(argument) = arguments.next() {
            if argument == "--" {
                parsed.positions.extend(arguments.by_ref());
            } else if argument == "-" || !argument.starts_with('-') {
                parsed.positions.push(argument);
            } else {
                let (name, attached) = match argument.split_once('=') {
                    Some((name, value)) if name.starts_with("--") => (name, Some(value)),
                    _ => (argument, None),
                };
                if name != "--help" && !known.contains(&name) {
                    return Err(no_such_option(usage, verb, name));
                }
                if name == "--confirm" {
                    parsed.confirm = attached.or_else(|| arguments.next());
                    if parsed.confirm.is_none() {
                        return Err(option_value_error(name, "requires an argument"));
                    }
                } else if attached.is_some() {
                    return Err(option_value_error(name, "does not take a value"));
                } else {
                    parsed.switches.push(name);
                }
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

/// Python prints these errors without the usage block.
fn option_value_error(option: &str, problem: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: Option '{option}' {problem}.\n"),
        ..OperatorOutput::default()
    }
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
