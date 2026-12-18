//! Dormant `gobby sessions restore`, ported from `src/gobby/cli/sessions.py`.
//!
//! The reference resolves through the same session lookup `show` uses, and the restore runs
//! on the native restore-transcript route with the looked-up UUID. `--path` and `--all` are
//! owed features: they are refused before any request.

use std::path::Path;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use super::dirty_paths::{failure, refusal_detail, LOGIN_HINT};
use super::{missing_value, no_value, nonempty, option_parts, stdout, usage, SHOW_PATH};
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

const SYNTAX: &str = "Usage: gobby sessions restore [OPTIONS] [SESSION_REF]";
const COMMAND: &str = "sessions restore";
const HELP: &str = "\n\n  Restore session transcript(s) from gzip archives to disk.\n\n  Useful when the CLI has purged the original transcript file but you want to\n  resume the session.\n\nOptions:\n  --all            Restore all sessions with archives\n  -p, --path TEXT  Override target path for restore\n  --json           Output as JSON\n  --help           Show this message and exit.\n";
const LOOKUP_FAILED: &str = "daemon could not look up the session";
const INVALID_ANSWER: &str = "daemon returned an invalid restore response";

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let (reference, json_format) = match parse(arguments) {
        Ok(request) => request,
        Err(output) => return output,
    };
    let id = match lookup(reference, cwd, client).await {
        Ok(id) => id,
        Err(output) => return output,
    };
    let id = id.to_string();
    let route = ["api", "sessions", id.as_str(), "restore-transcript"];
    let reply = match client.request(Method::POST, &route, &[], None, None).await {
        Ok(reply) => reply,
        Err(error) => return failure(&error.message),
    };
    if reply.status == StatusCode::UNAUTHORIZED {
        return failure(LOGIN_HINT);
    }
    if reply.status == StatusCode::NOT_FOUND {
        if let Some(text) = python_text(reply.body.as_ref()) {
            return plain(text);
        }
    }
    if !reply.status.is_success() {
        let code = reply.status.as_u16();
        return failure(&format!(
            "restore refused ({code}): {}",
            refusal_detail(reply)
        ));
    }
    // The route rereads the row, so its reply names the real destination even when a hook
    // writer moved transcript_path after the lookup.
    let Some(path) = reply
        .body
        .as_ref()
        .filter(|body| body["status"] == "restored")
        .and_then(|body| nonempty(body, "path"))
    else {
        return failure(INVALID_ANSWER);
    };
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

/// Click's order: parse every argument, then the command body's own checks.
fn parse(arguments: &[String]) -> Result<(&str, bool), OperatorOutput> {
    let invalid = |problem: &str| usage(SYNTAX, COMMAND, problem);
    let (mut all, mut path, mut json_format, mut help) = (false, false, false, false);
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
                attached
                    .or_else(|| remaining.next())
                    .ok_or_else(|| missing_value(flag))?;
                path = true;
            }
            (flag, _) => return Err(invalid(&format!("No such option '{flag}'."))),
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
    // Python treats an empty reference as missing.
    let Some(reference) = reference.filter(|reference| !all && !reference.is_empty()) else {
        return Err(invalid(if all {
            "Option '--all' is not yet supported."
        } else {
            "Provide a session reference or use --all"
        }));
    };
    if path {
        return Err(invalid("Option '--path' is not yet supported."));
    }
    Ok((reference, json_format))
}

/// The looked-up session's UUID, once its row passes Python's external_id and
/// transcript_path checks.
async fn lookup(
    reference: &str,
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
    if nonempty(&row, "transcript_path").is_none() {
        return Err(plain("No transcript_path for session."));
    }
    Ok(id)
}

/// The native route's 404 details, printed as Python's own messages.
fn python_text(body: Option<&Value>) -> Option<&'static str> {
    match body?["detail"].as_str()? {
        "No transcript archive found or original still exists" => {
            Some("No archive found or original file still exists.")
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
