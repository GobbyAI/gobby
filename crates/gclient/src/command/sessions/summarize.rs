//! Dormant `gobby sessions summarize`, ported from `src/gobby/cli/sessions.py`.
//!
//! `-s` resolves through the same session lookup `show` uses. Without it, the session is the
//! newest active one in the cwd project (every project without one) whose source is not
//! `system`, as Python's `get_active_session_id` chose. The summary comes from the native
//! generate-summary route with the CLI's options body, and the summary file is written here,
//! as Python wrote it.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use uuid::Uuid;

use super::dirty_paths::{failure, refusal_detail, LOGIN_HINT};
use super::{
    choice, list_rows, missing_value, no_value, nonempty, option_parts, stdout, usage, SHOW_PATH,
};
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use crate::command::option_suggestion::no_such_option;

const SYNTAX: &str = "Usage: gobby sessions summarize [OPTIONS] [NOTES_ARG]";
const COMMAND: &str = "sessions summarize";
const HELP: &str = "\n\n  Create a transcript-based archival summary for a session.\n\n  Extracts structured context from the session transcript: - Active gobby-task\n  - TodoWrite state - Files modified - Git commits and status - Initial goal -\n  Recent activity\n\n  Generates an LLM-powered summary with code-only fallback on failure.\n\n  Output destinations: - db: Save to database only - file: Write to file only\n  (in --path directory) - all: Save to both database and file\n\n  File output: summary saved as session_*.md.\n\n  If no session ID is provided, uses the current project's most recent active\n  session.\n\nOptions:\n  -s, --session-id TEXT   Session ID (defaults to current active session)\n  --output [db|file|all]  Where to save: db only, file only, or all (both)\n  --path TEXT             Directory path for file output\n  --notes TEXT            Additional notes to include in the summary\n  --help                  Show this message and exit.\n";
const OUTPUTS: &[&str] = &["db", "file", "all"];
const DEFAULT_PATH: &str = ".gobby/session_summaries/";
const LOOKUP_FAILED: &str = "daemon could not look up the session";
const INVALID_LIST: &str = "invalid session list response";
const INVALID_ANSWER: &str = "daemon returned an invalid summary response";
const NOT_PERSISTED: &str =
    "summary not saved to database: the session changed while it was generated";
/// Python's in-process run waited as long as generation took, and the route holds no bound of
/// its own, so the summary request has none (coordinator ruling). The shared client's connect
/// timeout still bounds reaching the daemon.
const UNBOUNDED: Duration = Duration::MAX;

struct Request<'a> {
    session: Option<&'a str>,
    output: &'a str,
    path: &'a str,
    notes: Option<&'a str>,
}

/// The selected session: its UUID and transcript path.
struct Selected {
    id: Uuid,
    transcript: bool,
}

/// The route's success reply.
struct Summary {
    markdown: String,
    persisted: bool,
    warning: Option<String>,
    facts: Option<Facts>,
}

struct Facts {
    active_task: bool,
    files_modified: u64,
    git_commits: u64,
    initial_goal: bool,
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let request = match parse(arguments) {
        Ok(request) => request,
        Err(output) => return output,
    };
    let selected = match select(request.session, cwd, client).await {
        Ok(Some(selected)) => selected,
        // Python's resolver failed with a ClickException it swallowed: exit 1, no output.
        Ok(None) => return silent_exit(),
        Err(output) => return output,
    };
    let id = selected.id.to_string();
    if !selected.transcript {
        return OperatorOutput {
            stderr: format!("Session {} has no transcript path.\n", &id[..12]),
            ..OperatorOutput::default()
        };
    }
    let summary = match generate(&id, &request, client).await {
        Ok(summary) => summary,
        Err(output) => return output,
    };
    render(&request, &id, &summary, cwd)
}

/// Click's order: every argument is parsed first, then `--help`, then the values' checks.
fn parse(arguments: &[String]) -> Result<Request<'_>, OperatorOutput> {
    let invalid = |problem: &str| usage(SYNTAX, COMMAND, problem);
    let (mut session, mut output, mut path, mut notes) = (None, None, None, None);
    let mut help = false;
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
        let (flag, attached) = option_parts(raw);
        let slot = match flag {
            "--help" if attached.is_none() => {
                help = true;
                continue;
            }
            "--help" => return Err(no_value(flag)),
            "-s" | "--session-id" => &mut session,
            "--output" => &mut output,
            "--path" => &mut path,
            "--notes" => &mut notes,
            _ => {
                let long_options = ["--help", "--notes", "--output", "--path", "--session-id"];
                return Err(invalid(&no_such_option(flag, &long_options)));
            }
        };
        let value = attached
            .or_else(|| remaining.next())
            .ok_or_else(|| missing_value(flag))?;
        *slot = Some(value);
    }
    if help {
        return Err(stdout(format!("{SYNTAX}{HELP}")));
    }
    let output = match output {
        Some(value) => choice(value, OUTPUTS, "'--output'").map_err(|problem| invalid(&problem))?,
        None => "all",
    };
    let notes_arg = match positionals.as_slice() {
        [] => None,
        [notes] => Some(*notes),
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
    Ok(Request {
        // Python treats an empty session ID as none given.
        session: session.filter(|session| !session.is_empty()),
        output,
        path: path.unwrap_or(DEFAULT_PATH),
        notes: notes.or(notes_arg),
    })
}

/// The session Python's resolver chose, `None` where it failed without output.
async fn select(
    reference: Option<&str>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<Option<Selected>, OperatorOutput> {
    let project = client
        .resolve_project(cwd, None)
        .await
        .map_err(OperatorOutput::from_error)?;
    let Some(reference) = reference else {
        let mut filters = vec![("status", "active")];
        filters.extend(project.as_deref().map(|project| ("project_id", project)));
        let rows = list_rows(&filters, usize::MAX, client)
            .await
            .map_err(|error| failure(&error.message))?;
        let Some(row) = rows.iter().find(|row| row["source"] != "system") else {
            return Ok(None);
        };
        return selected(row).map(Some).ok_or_else(|| failure(INVALID_LIST));
    };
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
        Some(true) => selected(&row)
            .map(Some)
            .ok_or_else(|| failure(LOOKUP_FAILED)),
        Some(false) => Ok(None),
        None => Err(failure(LOOKUP_FAILED)),
    }
}

fn selected(row: &Value) -> Option<Selected> {
    let id = Uuid::try_parse(row["id"].as_str()?).ok()?;
    Some(Selected {
        id,
        transcript: nonempty(row, "transcript_path").is_some(),
    })
}

async fn generate(
    id: &str,
    request: &Request<'_>,
    client: &OperatorClient,
) -> Result<Summary, OperatorOutput> {
    let body = json!({
        "notes": request.notes,
        "fallback": "code",
        "persist": request.output != "file",
    });
    let route = ["api", "sessions", id, "generate-summary"];
    let reply = client
        .request_with_deadline(Method::POST, &route, &[], None, Some(&body), UNBOUNDED)
        .await
        .map_err(|error| failure(&error.message))?;
    if reply.status == StatusCode::UNAUTHORIZED {
        return Err(failure(LOGIN_HINT));
    }
    if reply.status == StatusCode::NOT_FOUND
        && reply
            .body
            .as_ref()
            .is_some_and(|body| body["detail"] == "Session not found")
    {
        return Err(OperatorOutput {
            exit: 1,
            stderr: format!("Session not found: {id}\n"),
            ..OperatorOutput::default()
        });
    }
    if !reply.status.is_success() {
        let code = reply.status.as_u16();
        return Err(failure(&format!(
            "summarize refused ({code}): {}",
            refusal_detail(reply)
        )));
    }
    reply
        .body
        .as_ref()
        .and_then(summary)
        .ok_or_else(|| failure(INVALID_ANSWER))
}

fn summary(body: &Value) -> Option<Summary> {
    if body["status"] != "success" {
        return None;
    }
    let warning = match &body["warning"] {
        Value::Null => None,
        Value::String(warning) => Some(warning.clone()),
        _ => return None,
    };
    let facts = match &body["handoff_context"] {
        Value::Null => None,
        facts => Some(Facts {
            active_task: facts["active_task"].as_bool()?,
            files_modified: facts["files_modified"].as_u64()?,
            git_commits: facts["git_commits"].as_u64()?,
            initial_goal: facts["initial_goal"].as_bool()?,
        }),
    };
    Some(Summary {
        markdown: body["summary_markdown"].as_str()?.to_owned(),
        persisted: body["persisted"].as_bool()?,
        warning,
        facts,
    })
}

/// Python's lines, in Python's order.
fn render(request: &Request<'_>, id: &str, summary: &Summary, cwd: &Path) -> OperatorOutput {
    let mut out = String::new();
    let mut err = String::new();
    if let Some(warning) = &summary.warning {
        err.push_str(&format!("Warning: {}\n", escape_terminal_text(warning)));
    }
    let markdown = summary.markdown.as_str();
    let length = markdown.chars().count();
    if request.output != "file" && !markdown.is_empty() {
        if summary.persisted {
            out.push_str(&format!("Saved summary to database: {length} chars\n"));
        } else {
            err.push_str(&format!("Warning: {NOT_PERSISTED}\n"));
        }
    }
    let mut files = Vec::new();
    if request.output != "db" && !markdown.is_empty() {
        match write_summary(cwd, request.path, id, markdown) {
            Ok(shown) => {
                let shown = escape_terminal_text(&shown).into_owned();
                out.push_str(&format!("Saved summary to file: {shown}\n"));
                files.push(shown);
            }
            Err(error) => {
                err.push_str(&format!(
                    "Error writing file: {}\n",
                    escape_terminal_text(&error)
                ));
            }
        }
    }
    out.push_str(&format!(
        "\nCreated handoff context for session {}\n  Output: {}\n",
        &id[..12],
        request.output
    ));
    if !markdown.is_empty() {
        out.push_str(&format!("  Summary length: {length} chars\n"));
    }
    if let Some(facts) = &summary.facts {
        let yes_no = |value: bool| if value { "Yes" } else { "No" };
        out.push_str(&format!(
            "  Active task: {}\n  Files modified: {}\n  Git commits: {}\n  Initial goal: {}\n",
            yes_no(facts.active_task),
            facts.files_modified,
            facts.git_commits,
            yes_no(facts.initial_goal)
        ));
    }
    if let Some(notes) = request.notes.filter(|notes| !notes.is_empty()) {
        let preview: String = notes.chars().take(50).collect();
        let more = if notes.chars().nth(50).is_some() {
            "..."
        } else {
            ""
        };
        out.push_str(&format!(
            "  Notes: {}{more}\n",
            escape_terminal_text(&preview)
        ));
    }
    for file in files {
        out.push_str(&format!("  File: {file}\n"));
    }
    OperatorOutput {
        stdout: out,
        stderr: err,
        ..OperatorOutput::default()
    }
}

/// Python's file write: the directory created, `session_<unix seconds>_<id12>.md` written.
/// Returns the path as Python printed it, relative paths kept relative.
fn write_summary(cwd: &Path, raw: &str, id: &str, markdown: &str) -> Result<String, String> {
    let shown_dir = python_path(&expand_home(raw));
    let dir = cwd.join(&shown_dir);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs();
    let name = format!("session_{seconds}_{}.md", &id[..12]);
    std::fs::write(dir.join(&name), markdown).map_err(|error| error.to_string())?;
    Ok(shown_dir.join(name).to_string_lossy().into_owned())
}

/// `Path.expanduser` for `~` and `~/...`; the suffix stays relative to `HOME`.
fn expand_home(raw: &str) -> PathBuf {
    let rest = match raw.strip_prefix('~') {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/'),
        _ => return PathBuf::from(raw),
    };
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(rest),
        None => PathBuf::from(raw),
    }
}

/// `pathlib.Path`'s spelling: `.` segments, repeated and trailing separators dropped.
fn python_path(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}

fn silent_exit() -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        ..OperatorOutput::default()
    }
}
