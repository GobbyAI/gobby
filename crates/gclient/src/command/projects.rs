//! Dormant operator project verbs.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::machine::read_machine_id_from_home;
use gobby_core::project::{find_project_root, read_project_id, PERSONAL_PROJECT_ID};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{escape_terminal_text, status_error, OperatorClient, OperatorOutput, OperatorReply};
use crate::command::option_suggestion::no_such_option;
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
const PURGE_USAGE: &str = "Usage: gobby projects purge [OPTIONS] PROJECT_REF\n";
const PURGE_HELP: &str = "
  Permanently purge a project through the running daemon.

Options:
  --confirm TEXT  Confirm permanent deletion by entering the project name.
                  [required]
  --help          Show this message and exit.
";
/// Python's timeout for the purge request.
const PURGE_DEADLINE: Duration = Duration::from_secs(300);
const REBIND_USAGE: &str = "Usage: gobby projects rebind [OPTIONS] PROJECT_REF [PATH]\n";
const REBIND_HELP: &str = "
  Rebind this machine's checkout for PROJECT_REF to PATH (default: cwd).

  Verifies the local machine, validates the marker at PATH, then rebinds.
  Soft-deleted projects stay deleted. Ambiguous deleted names need a UUID or a
  PATH whose marker selects one row.

Options:
  --help  Show this message and exit.
";
const REBIND_CACHE_HINT: &str = "Note: a running daemon caches each project's root until it \
                                 restarts; run `gobby restart` so it uses the new checkout.\n";
const REPAIR_USAGE: &str = "Usage: gobby projects repair [OPTIONS]\n";
const REPAIR_HELP: &str = "
  Repair checkout/marker drift from the current directory.

  Without --fix, prints issues found. With --fix, registers a missing checkout
  only when the cwd marker is valid at this root.

Options:
  --fix   Apply fixes (default is dry-run)
  --help  Show this message and exit.
";
/// The projects that own no checkout: orphaned, migrated, global and personal.
const CHECKOUT_FREE: [&str; 4] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    PERSONAL_PROJECT_ID,
];
const INCLUDE_DELETED: &[(&str, &str)] = &[("include_deleted", "true")];
/// Names that can be neither renamed, deleted nor taken. The daemon's PATCH does not check them.
const SYSTEM_NAMES: [&str; 5] = ["_orphaned", "_migrated", "_personal", "_global", "gobby"];
const MISSING_REFERENCE: &str = "Missing argument 'PROJECT_REF'.";

/// Run the dormant projects group using arguments after `projects`.
pub async fn run(
    arguments: &[String],
    cwd: &Path,
    gobby_home: &Path,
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
        "purge" => purge(rest, client).await,
        "rebind" => rebind(rest, cwd, gobby_home, client).await,
        "repair" => repair(rest, cwd, gobby_home, client).await,
        option if option.starts_with('-') && option != "-" => {
            let name = if option.starts_with("--") {
                option.split_once('=').map_or(option, |(name, _)| name)
            } else {
                option
                    .char_indices()
                    .nth(2)
                    .map_or(option, |(end, _)| &option[..end])
            };
            if name == "--help" {
                return option_value_error(name, "does not take a value");
            }
            return unknown_option(GROUP_USAGE, "", name, &[]);
        }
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
    let mut rows = projects(client, &[]).await?;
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
            shown(row, "name")?,
            escape_terminal_text(id.get(..12).unwrap_or(id))
        );
        if let Some(root) = checkout_root(row)? {
            let _ = write!(stdout, "  {}", escape_terminal_text(root));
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
    let rows = projects(client, &[]).await?;
    let row = resolve(&rows, reference)?;
    if parsed.has("--json") {
        return OperatorOutput::json(&project(row)?);
    }
    let mut stdout = format!(
        "Project: {}\n  ID: {}\n",
        shown(row, "name")?,
        shown(row, "id")?
    );
    if let Some(root) = checkout_root(row)? {
        let _ = writeln!(stdout, "  Checkout: {}", escape_terminal_text(root));
    }
    let _ = writeln!(stdout, "  Created: {}", shown(row, "created_at")?);
    let _ = writeln!(stdout, "  Updated: {}", shown(row, "updated_at")?);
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
    let rows = projects(client, &[]).await?;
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
    let old_name = escape_terminal_text(old_name);
    let new_name = escape_terminal_text(new_name);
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
    let (reference, confirm) = match confirmed(arguments, DELETE_USAGE, DELETE_HELP, " delete") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    let rows = projects(client, &[]).await?;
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
        stdout: format!("Deleted project: {}\n", escape_terminal_text(name)),
        ..OperatorOutput::default()
    })
}

/// Purge through the daemon, which refuses protected projects. A name that several projects have
/// held is refused here, where Python picks one of them.
async fn purge(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let (reference, confirm) = match confirmed(arguments, PURGE_USAGE, PURGE_HELP, " purge") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    let rows = projects(client, INCLUDE_DELETED).await?;
    let row = match find(&rows, "id", reference) {
        Some(row) => row,
        None => match named(&rows, reference)[..] {
            [] => return Err(not_found(reference)),
            [row] => row,
            _ => {
                return Err(refusal(format!(
                    "ambiguous project name '{reference}'; use a UUID"
                )))
            }
        },
    };
    let name = text(row, "name")?;
    if confirm != name {
        return Err(refusal(format!(
            "Confirmation mismatch. Enter the exact project name: {name}"
        )));
    }
    let reply = client
        .request_with_deadline(
            Method::POST,
            &["api", "projects", text(row, "id")?, "purge"],
            &[],
            None,
            None,
            PURGE_DEADLINE,
        )
        .await?;
    let purged = reply.status.is_success();
    let mut body = reply.into_json().map_err(|mut error| {
        if !purged {
            error.message = format!("Purge failed: {}", error.message);
        }
        error
    })?;
    body.sort_all_objects();
    OperatorOutput::json(&body)
}

/// Rebind this machine's checkout through the daemon, which validates the machine, the path and
/// its marker.
async fn rebind(
    arguments: &[String],
    cwd: &Path,
    gobby_home: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &[], REBIND_USAGE, " rebind") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(REBIND_USAGE, REBIND_HELP));
    }
    let (reference, path) = match parsed.positions[..] {
        [] => return Ok(usage_error(REBIND_USAGE, " rebind", MISSING_REFERENCE)),
        [reference] => (reference, cwd),
        [reference, path] => (reference, Path::new(path)),
        [_, _, ref extra @ ..] => return Ok(extra_arguments(REBIND_USAGE, " rebind", extra)),
    };
    let root = root_candidate(path);
    let rows = projects(client, INCLUDE_DELETED).await?;
    let row = resolve_retained(&rows, reference, &root)?;
    let (name, id) = (text(row, "name")?, text(row, "id")?);
    let machine = read_machine_id_from_home(gobby_home)
        .map_err(|_| refusal("Local machine ID is unavailable".to_owned()))?;
    let root = root
        .to_str()
        .ok_or_else(|| refusal("checkout root is not UTF-8".to_owned()))?;
    let reply = client
        .request(
            Method::POST,
            &["api", "projects", id, "checkouts", &machine, "rebind"],
            &[],
            None,
            Some(&json!({"root_path": root})),
        )
        .await?
        .into_json()?;
    let rebound = checkout_root(&reply)?
        .ok_or_else(|| CommandError::connection("daemon returned no checkout"))?;
    Ok(OperatorOutput {
        stdout: format!(
            "Rebound {} ({}) to {}\n{REBIND_CACHE_HINT}",
            escape_terminal_text(name),
            escape_terminal_text(id),
            escape_terminal_text(rebound)
        ),
        ..OperatorOutput::default()
    })
}

/// Report, or with `--fix` register, this machine's checkout of the project marked at the working
/// directory. The daemon checks the root against isolation paths and overlays only when it
/// registers; no route offers that check to a dry run.
async fn repair(
    arguments: &[String],
    cwd: &Path,
    gobby_home: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parsed = match Arguments::parse(arguments, &["--fix"], REPAIR_USAGE, " repair") {
        Ok(parsed) => parsed,
        Err(output) => return Ok(output),
    };
    if parsed.has("--help") {
        return Ok(help(REPAIR_USAGE, REPAIR_HELP));
    }
    if !parsed.positions.is_empty() {
        return Ok(extra_arguments(REPAIR_USAGE, " repair", &parsed.positions));
    }
    read_machine_id_from_home(gobby_home)
        .map_err(|_| refusal("Local machine ID is unavailable".to_owned()))?;
    let root = root_candidate(cwd);
    let invalid_root = || {
        refusal(format!(
            "checkout root '{}' is not a platform-local normalized absolute path",
            root.display()
        ))
    };
    if !root.is_absolute() || !root.is_dir() {
        return Err(invalid_root());
    }
    let marker = root.join(".gobby").join("project.json");
    if !marker.exists() {
        return Ok(OperatorOutput {
            exit: 1,
            stdout: "Run 'gobby init' to initialize a project here.\n".to_owned(),
            stderr: "No .gobby/project.json found in current directory.\n".to_owned(),
        });
    }
    let local: Value = std::fs::read_to_string(&marker)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))
        .map_err(|error| refusal(format!("Failed to read project.json: {error}")))?;
    let id = local
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| refusal("project.json missing 'id' field.".to_owned()))?;
    let unknown = || OperatorOutput {
        exit: 1,
        stdout: "The project may have been deleted. Run 'gobby init' to re-register.\n".to_owned(),
        stderr: format!(
            "Project {} not found in database.\n",
            escape_terminal_text(id)
        ),
    };
    // Python finds no project for an ID that is not a UUID, so none is sent to the daemon.
    let Ok(uuid) = Uuid::parse_str(id) else {
        return Ok(unknown());
    };
    // Compared in canonical form, so another spelling of a sentinel is refused too.
    let uuid = uuid.to_string();
    if CHECKOUT_FREE.contains(&uuid.as_str()) {
        return Err(refusal(format!(
            "checkout-free sentinel project {uuid} cannot own a checkout"
        )));
    }
    let reply = client
        .request(Method::GET, &["api", "projects", &uuid], &[], None, None)
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(unknown());
    }
    let row = reply_json(reply)?;
    let name = text(&row, "name")?;
    let canonical = std::fs::canonicalize(&root).map_err(|_| invalid_root())?;
    let canonical = canonical
        .to_str()
        .ok_or_else(|| refusal("checkout root is not UTF-8".to_owned()))?;
    let (shown_name, shown_root) = (escape_terminal_text(name), escape_terminal_text(canonical));
    let stdout = match checkout_root(&row)? {
        Some(existing) if existing == canonical => "No drift.\n".to_owned(),
        Some(existing) => {
            return Ok(OperatorOutput {
                exit: 1,
                stderr: format!(
                    "Local checkout is {}; cwd is {shown_root}. Use `gobby projects rebind {} {}`.\n",
                    escape_terminal_text(existing),
                    escape_terminal_text(&shell_word(name)),
                    escape_terminal_text(&shell_word(canonical)),
                ),
                ..OperatorOutput::default()
            });
        }
        None if !parsed.has("--fix") => format!(
            "Missing local checkout for {shown_name} at {shown_root}.\n\
             Run with --fix to register this checkout.\n"
        ),
        None => {
            let reply = client
                .request(
                    Method::POST,
                    &["api", "projects", &uuid, "checkouts"],
                    &[],
                    None,
                    Some(&json!({"root_path": canonical})),
                )
                .await?;
            let reply = reply_json(reply)?;
            let created = checkout_root(&reply)?
                .ok_or_else(|| CommandError::connection("daemon returned no checkout"))?;
            format!(
                "Created local checkout for {shown_name} at {}.\n",
                escape_terminal_text(created)
            )
        }
    };
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

/// A reply's JSON. Any 5xx is described by its status alone, because its body can quote backend
/// output.
fn reply_json(reply: OperatorReply) -> Result<Value, CommandError> {
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    reply.into_json()
}

/// `word` as one shell word, quoted as Python's `shlex.quote` quotes it.
fn shell_word(word: &str) -> Cow<'_, str> {
    let plain =
        |character: char| character.is_ascii_alphanumeric() || "@%+=:,./_-".contains(character);
    if !word.is_empty() && word.chars().all(plain) {
        return Cow::Borrowed(word);
    }
    Cow::Owned(format!("'{}'", word.replace('\'', r#"'"'"'"#)))
}

/// An absolute path without `.` and `..`. The daemon refuses any other path, so it is sent as is.
fn root_candidate(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_owned();
    }
    let mut root = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                root.pop();
            }
            component => root.push(component),
        }
    }
    root
}

/// The project `reference` names: by UUID, then the live one, then the only deleted one, then the
/// deleted one the marker at `root` names.
fn resolve_retained<'a>(
    rows: &'a [Value],
    reference: &str,
    root: &Path,
) -> Result<&'a Value, CommandError> {
    if let Ok(id) = Uuid::parse_str(reference) {
        return find(rows, "id", &id.to_string()).ok_or_else(|| not_found(reference));
    }
    let (deleted, live): (Vec<_>, Vec<_>) = named(rows, reference)
        .into_iter()
        .partition(|row| row.get("deleted_at").is_some_and(|at| !at.is_null()));
    match (&live[..], &deleted[..]) {
        ([row], _) | ([], [row]) => Ok(row),
        ([], [_, _, ..]) => marker_id(root)
            .and_then(|id| deleted.into_iter().find(|row| row["id"] == id))
            .ok_or_else(|| {
                refusal(format!(
                    "ambiguous project name '{reference}'; use a UUID or a PATH whose marker \
                     selects one"
                ))
            }),
        _ => Err(not_found(reference)),
    }
}

fn marker_id(root: &Path) -> Option<String> {
    if !root.is_absolute() || !root.is_dir() {
        return None;
    }
    read_project_id(&find_project_root(root)?).ok()
}

/// The reference and the confirmation of a verb that destroys a project, or what to print instead.
fn confirmed<'a>(
    arguments: &'a [String],
    usage: &str,
    body: &str,
    verb: &str,
) -> Result<(&'a str, &'a str), OperatorOutput> {
    let parsed = Arguments::parse(arguments, &["--confirm"], usage, verb)?;
    if parsed.has("--help") {
        return Err(help(usage, body));
    }
    let Some((reference, extra)) = parsed.positions.split_first() else {
        return Err(usage_error(usage, verb, MISSING_REFERENCE));
    };
    let Some(confirm) = parsed.confirm else {
        return Err(usage_error(usage, verb, "Missing option '--confirm'."));
    };
    if !extra.is_empty() {
        return Err(extra_arguments(usage, verb, extra));
    }
    Ok((*reference, confirm))
}

fn not_found(reference: &str) -> CommandError {
    refusal(format!("Project not found: {reference}"))
}

fn named<'a>(rows: &'a [Value], name: &str) -> Vec<&'a Value> {
    rows.iter()
        .filter(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .collect()
}

/// A one-line refusal. It may quote project names and arguments, so it is escaped here.
fn refusal(message: String) -> CommandError {
    CommandError {
        code: 1,
        message: escape_terminal_text(&message).into_owned(),
    }
}

fn find<'a>(rows: &'a [Value], key: &str, value: &str) -> Option<&'a Value> {
    rows.iter()
        .find(|row| row.get(key).and_then(Value::as_str) == Some(value))
}

fn resolve<'a>(rows: &'a [Value], reference: &str) -> Result<&'a Value, CommandError> {
    find(rows, "id", reference)
        .or_else(|| find(rows, "name", reference))
        .ok_or_else(|| not_found(reference))
}

async fn projects(
    client: &OperatorClient,
    query: &[(&str, &str)],
) -> Result<Vec<Value>, CommandError> {
    let reply = client
        .request(Method::GET, &["api", "projects"], query, None, None)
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

/// A field as text output prints it. Comparisons and requests use `text`.
fn shown<'a>(row: &'a Value, key: &str) -> Result<Cow<'a, str>, CommandError> {
    text(row, key).map(escape_terminal_text)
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
                    _ if argument.starts_with("--") => (argument, None),
                    // Click reports a short cluster by its first letter.
                    _ => (
                        argument
                            .char_indices()
                            .nth(2)
                            .map_or(argument, |(end, _)| &argument[..end]),
                        None,
                    ),
                };
                if name != "--help" && !known.contains(&name) {
                    return Err(unknown_option(usage, verb, name, known));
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

/// `known` lists the verb's long options other than `--help`.
fn unknown_option(usage: &str, verb: &str, option: &str, known: &[&str]) -> OperatorOutput {
    let long_options: Vec<&str> = std::iter::once("--help")
        .chain(known.iter().copied())
        .collect();
    usage_error(usage, verb, &no_such_option(option, &long_options))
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

/// The message may quote arguments, so it is escaped here.
fn usage_error(usage: &str, verb: &str, message: &str) -> OperatorOutput {
    let message = escape_terminal_text(message);
    OperatorOutput {
        exit: 2,
        stderr: format!("{usage}Try 'gobby projects{verb} --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}
