//! Dormant `gobby sessions restore`, ported from `src/gobby/cli/sessions.py`.
//!
//! The reference resolves through the same session lookup `show` uses. Without `--path` the
//! restore runs on the native restore-transcript route with the looked-up UUID. With it, the
//! archived transcript streams from the transcript route's archive-only answer and is written
//! to the typed path here, with no processing-state reset, as Python's CLI does. `--all` wins
//! over a reference and `--path`: one POST to the native restore-transcripts route restores
//! every archive, and the list it answers is printed as Python prints it.

use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::files_home::held_folder::HeldFolder;
use reqwest::{Method, Response, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use super::dirty_paths::{failure, refusal_detail, LOGIN_HINT};
use super::{missing_value, no_value, nonempty, option_parts, stdout, usage, SHOW_PATH};
use crate::command::operator::{
    escape_terminal_text, Fetched, OperatorClient, OperatorOutput, OperatorReply,
};
use crate::command::option_suggestion::no_such_option;

const SYNTAX: &str = "Usage: gobby sessions restore [OPTIONS] [SESSION_REF]";
const COMMAND: &str = "sessions restore";
const HELP: &str = "\n\n  Restore session transcript(s) from gzip archives to disk.\n\n  Useful when the CLI has purged the original transcript file but you want to\n  resume the session.\n\nOptions:\n  --all            Restore all sessions with archives\n  -p, --path TEXT  Override target path for restore\n  --json           Output as JSON\n  --help           Show this message and exit.\n";
const LOOKUP_FAILED: &str = "daemon could not look up the session";
const INVALID_ANSWER: &str = "daemon returned an invalid restore response";
const NOT_RESTORED: &str = "No archive found or original file still exists.";
/// The header the archive-only answer carries; a route that ignored the selector lacks it.
const ARCHIVE_SOURCE: &str = "x-gobby-transcript-source";
/// The archive streams for as long as it takes; the connection still has its own timeout.
const UNBOUNDED: Duration = Duration::MAX;

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let (reference, path, json_format) = match parse(arguments) {
        Ok(request) => request,
        Err(output) => return output,
    };
    if !client.has_credential() {
        return failure(LOGIN_HINT);
    }
    let Some(reference) = reference else {
        return restore_every(client, json_format).await;
    };
    let id = match lookup(reference, path.is_none(), cwd, client).await {
        Ok(id) => id.to_string(),
        Err(output) => return output,
    };
    let restored = match path {
        Some(typed) => restore_to(&id, typed, cwd, client).await,
        None => restore_recorded(&id, client).await,
    };
    match restored {
        Ok(path) => report(&id, &path, json_format),
        Err(output) => output,
    }
}

/// The native route restores to the recorded path and resets processing state.
async fn restore_recorded(id: &str, client: &OperatorClient) -> Result<String, OperatorOutput> {
    let route = ["api", "sessions", id, "restore-transcript"];
    let reply = client
        .request(Method::POST, &route, &[], None, None)
        .await
        .map_err(|error| failure(&error.message))?;
    if !reply.status.is_success() {
        return Err(refused(reply));
    }
    // The route rereads the row, so its reply names the real destination even when a hook
    // writer moved transcript_path after the lookup.
    reply
        .body
        .as_ref()
        .filter(|body| body["status"] == "restored")
        .and_then(|body| nonempty(body, "path"))
        .map(str::to_owned)
        .ok_or_else(|| failure(INVALID_ANSWER))
}

/// `--all`: one POST restores every archive on the daemon. Only a 200 carrying the batch
/// header, whose body is a list of Python's item shapes, is the route's own answer.
async fn restore_every(client: &OperatorClient, json_format: bool) -> OperatorOutput {
    let route = ["api", "sessions", "restore-transcripts"];
    let response = match client.fetch(Method::POST, &route, &[], UNBOUNDED).await {
        Ok(Fetched::Streaming(response)) => response,
        Ok(Fetched::Refused(reply)) => return refused(reply),
        Err(error) => return failure(&error.message),
    };
    let marked = response
        .headers()
        .get(BATCH_MARKER)
        .is_some_and(|marker| marker == "native");
    if response.status() != StatusCode::OK || !marked {
        return failure(INVALID_ANSWER);
    }
    let list = response
        .bytes()
        .await
        .ok()
        .and_then(|body| serde_json::from_slice::<Value>(&body).ok());
    let Some((list, items)) = list
        .as_ref()
        .and_then(|list| Some((list, batch_items(list)?)))
    else {
        return failure(INVALID_ANSWER);
    };
    if json_format {
        return OperatorOutput::json(list).unwrap_or_else(OperatorOutput::from_error);
    }
    stdout(batch_text(&items))
}

/// The header the batch answer carries.
const BATCH_MARKER: &str = "x-gobby-restore-batch";

/// One item of the batch list, in Python's shapes.
enum BatchItem<'a> {
    Restored { session_id: &'a str, path: &'a str },
    Skipped { reference: &'a str, reason: &'a str },
}

/// Every item of `list`, or none when any item is not one of Python's shapes.
fn batch_items(list: &Value) -> Option<Vec<BatchItem<'_>>> {
    list.as_array()?.iter().map(batch_item).collect()
}

fn batch_item(item: &Value) -> Option<BatchItem<'_>> {
    let object = item.as_object().filter(|object| object.len() == 3)?;
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    let session_id = || text("session_id").filter(|id| Uuid::try_parse(id).is_ok());
    match text("status")? {
        "restored" => Some(BatchItem::Restored {
            session_id: session_id()?,
            path: text("path").filter(|path| !path.is_empty())?,
        }),
        "skipped" => match text("reason")? {
            reason @ "no session/path" => Some(BatchItem::Skipped {
                reference: text("external_id")?,
                reason,
            }),
            reason @ ("original exists" | "outside transcript folders") => {
                Some(BatchItem::Skipped {
                    reference: session_id()?,
                    reason,
                })
            }
            _ => None,
        },
        _ => None,
    }
}

/// Python's lines: each restored row, the skipped block when any, then the total.
fn batch_text(items: &[BatchItem<'_>]) -> String {
    let short = |reference: &str| {
        escape_terminal_text(&reference.chars().take(12).collect::<String>()).into_owned()
    };
    let mut text = String::new();
    let mut skipped = Vec::new();
    let mut restored = 0;
    for item in items {
        match item {
            BatchItem::Restored { session_id, path } => {
                restored += 1;
                text.push_str(&format!(
                    "Restored {} -> {}\n",
                    short(session_id),
                    escape_terminal_text(path)
                ));
            }
            BatchItem::Skipped { reference, reason } => {
                skipped.push(format!("  {}: {reason}\n", short(reference)));
            }
        }
    }
    if !skipped.is_empty() {
        text.push_str(&format!("\nSkipped {} session(s)\n", skipped.len()));
        text.extend(skipped);
    }
    text.push_str(&format!("\nRestored {restored} transcript(s)\n"));
    text
}

/// Python's `restore_transcript` to a typed path: an existing file is left alone, and the
/// archive streams into a private stage that is published only if nothing took the name.
async fn restore_to(
    id: &str,
    typed: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<String, OperatorOutput> {
    // Like Python's `Path`: repeated separators, `.` parts and a trailing separator drop out,
    // while `..` stays for the file system to follow. The output keeps the typed string.
    let target: PathBuf = cwd.join(typed).components().collect();
    if target.is_file() {
        return Err(plain(NOT_RESTORED));
    }
    let route = ["api", "sessions", id, "transcript"];
    let response = match client
        .fetch(Method::GET, &route, &[("source", "archive")], UNBOUNDED)
        .await
    {
        Ok(Fetched::Streaming(response)) => response,
        Ok(Fetched::Refused(reply)) => return Err(refused(reply)),
        Err(error) => return Err(failure(&error.message)),
    };
    let marked = response
        .headers()
        .get(ARCHIVE_SOURCE)
        .is_some_and(|source| source == "archive");
    if response.status() != StatusCode::OK || !marked {
        return Err(failure(INVALID_ANSWER));
    }
    write_archive(response, &target)
        .await
        .map_err(|_| plain(NOT_RESTORED))?;
    Ok(typed.to_owned())
}

/// The file's name inside its stage folder.
const STAGED: &str = "transcript";

/// Streams into a fresh owner-only folder beside the target, then moves the file into place
/// without replacing anything that holds the name by then. Every step after the target's
/// folder is held goes through held descriptors, and the stage is removed however this ends,
/// a dropped future included.
async fn write_archive(mut response: Response, target: &Path) -> io::Result<()> {
    let (Some(folder), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let folder = hold_creating(folder)?;
    let stage_name = format!(
        ".gobby-restore-{}",
        &Uuid::new_v4().simple().to_string()[..16]
    );
    let stage = Stage {
        stage: folder
            .create_private_folder(OsStr::new(&stage_name))
            .map_err(io::Error::other)?,
        folder,
        name: stage_name,
    };
    let mut file = stage
        .stage
        .create(OsStr::new(STAGED))
        .map_err(io::Error::other)?;
    while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
        file.write_all(&chunk)?;
    }
    drop(file);
    stage
        .stage
        .rename_new_into(OsStr::new(STAGED), &stage.folder, name)
        .map_err(io::Error::other)
}

/// A stage folder and the folder that holds it. Dropping it removes the staged file, if still
/// there, through the stage's descriptor, then the empty stage wherever that can't reach a
/// folder swapped in under its name. Where it can, the empty stage stays.
struct Stage {
    stage: HeldFolder,
    folder: HeldFolder,
    name: String,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.stage.remove(OsStr::new(STAGED));
        let _ = self
            .folder
            .remove_private_folder(OsStr::new(&self.name), &self.stage);
    }
}

/// Holds `path`, creating missing folders as Python's `mkdir(parents=True)` does. The deepest
/// existing ancestor resolves through the file system, links included; each missing part is
/// then created or entered through held descriptors, and `..` steps back out.
fn hold_creating(path: &Path) -> io::Result<HeldFolder> {
    let (mut base, missing) = existing_ancestor(path)?;
    let mut held = vec![HeldFolder::hold(&base).map_err(io::Error::other)?];
    for part in missing.components() {
        match part {
            Component::Normal(name) => {
                let inner = held
                    .last()
                    .map(|folder| folder.create_folder(name))
                    .ok_or(io::ErrorKind::NotFound)?
                    .map_err(io::Error::other)?;
                held.push(inner);
            }
            Component::ParentDir if held.len() > 1 => drop(held.pop()),
            Component::ParentDir => {
                base.pop();
                held = vec![HeldFolder::hold(&base).map_err(io::Error::other)?];
            }
            _ => {}
        }
    }
    held.pop().ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// The canonical deepest existing ancestor of `path`, and the parts of `path` below it.
fn existing_ancestor(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    for ancestor in path.ancestors() {
        if let Ok(base) = ancestor.canonicalize() {
            let missing = path.strip_prefix(ancestor).map_err(io::Error::other)?;
            return Ok((base, missing.to_path_buf()));
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

/// A refused reply: the login hint, Python's text for the known 404s, or the status and
/// detail (status alone for a 5xx).
fn refused(reply: OperatorReply) -> OperatorOutput {
    if reply.status == StatusCode::UNAUTHORIZED {
        return failure(LOGIN_HINT);
    }
    if reply.status == StatusCode::NOT_FOUND {
        if let Some(text) = python_text(reply.body.as_ref()) {
            return plain(text);
        }
    }
    let code = reply.status.as_u16();
    failure(&format!(
        "restore refused ({code}): {}",
        refusal_detail(reply)
    ))
}

fn report(id: &str, path: &str, json_format: bool) -> OperatorOutput {
    if json_format {
        let rows = json!([{"session_id": id, "path": path, "status": "restored"}]);
        return OperatorOutput::json(&rows).unwrap_or_else(OperatorOutput::from_error);
    }
    stdout(format!(
        "Restored {} -> {}\n\nRestored 1 transcript(s)\n",
        &id[..12],
        escape_terminal_text(path)
    ))
}

/// Click's order: parse every argument, then the command body's own checks. No reference
/// means `--all`.
type Parsed<'a> = (Option<&'a str>, Option<&'a str>, bool);

fn parse(arguments: &[String]) -> Result<Parsed<'_>, OperatorOutput> {
    let invalid = |problem: &str| usage(SYNTAX, COMMAND, problem);
    let (mut all, mut json_format, mut help) = (false, false, false);
    let mut path = None;
    let mut positionals = Vec::new();
    let mut scanning_options = true;
    let mut remaining = arguments.iter().map(String::as_str);
    while let Some(raw) = remaining.next() {
        if scanning_options && raw == "--" {
            scanning_options = false;
            continue;
        }
        if !scanning_options || !raw.starts_with('-') || raw == "-" {
            positionals.push(raw);
            continue;
        }
        match option_parts(raw) {
            // Click answers --help only after every argument parses.
            ("--help", None) => help = true,
            ("--all", None) => all = true,
            ("--json", None) => json_format = true,
            (flag @ ("--help" | "--all" | "--json"), Some(_)) => return Err(no_value(flag)),
            (flag @ ("-p" | "--path"), attached) => {
                path = Some(
                    attached
                        .or_else(|| remaining.next())
                        .ok_or_else(|| missing_value(flag))?,
                );
            }
            (flag, _) => {
                let long_options = ["--all", "--help", "--json", "--path"];
                return Err(invalid(&no_such_option(flag, &long_options)));
            }
        }
    }
    if help {
        return Err(stdout(format!("{SYNTAX}{HELP}")));
    }
    let reference = match positionals.as_slice() {
        [] => None,
        [reference] => Some(*reference),
        [_, extra @ ..] => {
            let label = if extra.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            return Err(invalid(&format!(
                "Got unexpected extra {label} ({})",
                extra.join(" ")
            )));
        }
    };
    // `--all` wins over a reference and ignores `--path`, as Python's command does.
    if all {
        return Ok((None, None, json_format));
    }
    // Python treats an empty reference as missing.
    let Some(reference) = reference.filter(|reference| !reference.is_empty()) else {
        return Err(invalid("Provide a session reference or use --all"));
    };
    // Python's `target_path or session.transcript_path`: an empty path means none.
    Ok((
        Some(reference),
        path.filter(|path| !path.is_empty()),
        json_format,
    ))
}

/// The looked-up session's UUID, once its row passes Python's external_id check and, when
/// no path was typed, its transcript_path check.
async fn lookup(
    reference: &str,
    needs_transcript_path: bool,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<Uuid, OperatorOutput> {
    let project = client
        .resolve_project(cwd, None)
        .await
        .map_err(OperatorOutput::from_error)?;
    let request = json!({"session_id": reference});
    let reply = client
        .request(
            Method::POST,
            SHOW_PATH,
            &[],
            project.as_deref(),
            Some(&request),
        )
        .await
        .map_err(|error| failure(&error.message))?;
    if reply.status == StatusCode::UNAUTHORIZED {
        return Err(failure(LOGIN_HINT));
    }
    let row = reply
        .body
        .filter(|body| reply.status.is_success() && body["success"] == true)
        .map(|mut body| body["result"].take())
        .ok_or_else(|| failure(LOOKUP_FAILED))?;
    match row["found"].as_bool() {
        Some(true) => {}
        Some(false) => return Err(failure(&format!("Session '{reference}' not found"))),
        None => return Err(failure(LOOKUP_FAILED)),
    }
    let id = row["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or_else(|| failure(LOOKUP_FAILED))?;
    if nonempty(&row, "external_id").is_none() {
        return Err(plain("Session not found or missing external_id."));
    }
    if needs_transcript_path && nonempty(&row, "transcript_path").is_none() {
        return Err(plain("No transcript_path for session."));
    }
    Ok(id)
}

/// The native route's 404 details, printed as Python's own messages.
fn python_text(body: Option<&Value>) -> Option<&'static str> {
    match body?["detail"].as_str()? {
        "No transcript archive found or original still exists" | "No transcript archive found" => {
            Some(NOT_RESTORED)
        }
        "Session not found" => Some("Session not found or missing external_id."),
        "Session missing external_id/transcript_path" => Some("No transcript_path for session."),
        _ => None,
    }
}

fn plain(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{message}\n"),
        ..OperatorOutput::default()
    }
}
