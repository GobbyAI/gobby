//! Dormant `gobby sessions approve-dirty-paths`, ported from
//! `src/gobby/cli/sessions_dirty_paths.py`.
//!
//! The daemon accepts the approval only from the operator API key, so the request carries
//! the client's bearer and nothing else: no project header and no identity headers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};

use super::{missing_value, no_value, option_parts, stdout, usage};
use crate::command::operator::{
    escape_terminal_text, OperatorClient, OperatorOutput, OperatorReply,
};
use crate::command::option_suggestion::no_such_option;

const SYNTAX: &str = "Usage: gobby sessions approve-dirty-paths [OPTIONS] SESSION_REF PATHS...";
const COMMAND: &str = "sessions approve-dirty-paths";
const HELP: &str = "\n\n  Let SESSION_REF write exactly PATHS, dirty with no live owner, in one\n  checkout.\n\n  Agent sessions are refused unless their installed definition exempts them from\n  the configured refusal rules. The daemon accepts the approval only from the\n  bootstrap operator API key, so run `gobby auth login` first. SESSION_REF is a\n  session UUID or <project>#N. Each path stays approved only while its content\n  matches what it is now. A new approval replaces the session's earlier one for\n  the checkout. The approval also clears the session's overlap records for PATHS\n  and retires in-flight calls that ended sessions left in the checkout; the\n  reason is recorded with it.\n\nOptions:\n  --checkout DIRECTORY  Checkout root the paths belong to.  [required]\n  --reason TEXT         Why these paths are released. Recorded with the\n                        approval.  [required]\n  --help                Show this message and exit.\n";
pub(super) const LOGIN_HINT: &str =
    "operator API key unavailable or unregistered; run: gobby auth login";
const INVALID_ANSWER: &str = "daemon returned an invalid approval response";
const DEADLINE: Duration = Duration::from_secs(30);

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let request = match parse(arguments, cwd) {
        Ok(request) => request,
        Err(output) => return output,
    };
    if !client.has_credential() {
        return failure(LOGIN_HINT);
    }
    let Ok(root) = std::fs::canonicalize(&request.checkout) else {
        return failure("checkout root could not be resolved");
    };
    let Some(root) = root.to_str() else {
        return failure("checkout root is not valid UTF-8");
    };
    let body = json!({
        "checkout_root": root,
        "paths": request.paths,
        "reason": request.reason,
    });
    let path = ["api", "sessions", request.reference, "dirty-path-approvals"];
    let reply = match client
        .request_with_deadline(Method::POST, &path, &[], None, Some(&body), DEADLINE)
        .await
    {
        Ok(reply) => reply,
        Err(error) => return failure(&error.message),
    };
    if reply.status.as_u16() == 401 {
        return failure(LOGIN_HINT);
    }
    if !reply.status.is_success() {
        let code = reply.status.as_u16();
        return failure(&format!(
            "approval refused ({code}): {}",
            refusal_detail(reply)
        ));
    }
    match render(reply.body.as_ref(), root) {
        Some(text) => stdout(text),
        None => failure(INVALID_ANSWER),
    }
}

struct Request<'a> {
    reference: &'a str,
    checkout: PathBuf,
    reason: &'a str,
    paths: Vec<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Param {
    Checkout,
    Reason,
    SessionRef,
    Paths,
}

/// Click's parse, then its parameter processing: options in the order they first appear,
/// then both arguments, then the options never given, each failing at its first problem.
fn parse<'a>(arguments: &'a [String], cwd: &Path) -> Result<Request<'a>, OperatorOutput> {
    let invalid = |problem: &str| usage(SYNTAX, COMMAND, problem);
    let mut checkout = None;
    let mut reason = None;
    let mut help = false;
    let mut order = Vec::new();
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
        let (param, slot) = match flag {
            "--help" if attached.is_none() => {
                help = true;
                continue;
            }
            "--help" => return Err(no_value(flag)),
            "--checkout" => (Param::Checkout, &mut checkout),
            "--reason" => (Param::Reason, &mut reason),
            _ => {
                let long_options = ["--checkout", "--help", "--reason"];
                return Err(invalid(&no_such_option(flag, &long_options)));
            }
        };
        let value = attached
            .or_else(|| remaining.next())
            .ok_or_else(|| missing_value(flag))?;
        if !order.contains(&param) {
            order.push(param);
        }
        *slot = Some(value);
    }
    if help {
        return Err(stdout(format!("{SYNTAX}{HELP}")));
    }
    order.extend([Param::SessionRef, Param::Paths]);
    for param in [Param::Checkout, Param::Reason] {
        if !order.contains(&param) {
            order.push(param);
        }
    }
    let mut directory = None;
    for param in order {
        match param {
            Param::Checkout => {
                let value = checkout.ok_or_else(|| invalid("Missing option '--checkout'."))?;
                directory =
                    Some(checked_directory(value, cwd).map_err(|problem| invalid(&problem))?);
            }
            Param::Reason if reason.is_none() => return Err(invalid("Missing option '--reason'.")),
            Param::SessionRef if positionals.is_empty() => {
                return Err(invalid("Missing argument 'SESSION_REF'."));
            }
            Param::Paths if positionals.len() < 2 => {
                return Err(invalid("Missing argument 'PATHS...'."));
            }
            Param::Reason | Param::SessionRef | Param::Paths => {}
        }
    }
    match (directory, reason, positionals.split_first()) {
        (Some(checkout), Some(reason), Some((reference, paths))) => Ok(Request {
            reference,
            checkout,
            reason,
            paths: paths.to_vec(),
        }),
        _ => unreachable!("every parameter was checked"),
    }
}

/// Click's `Path(exists=True, file_okay=False)` check, relative to the caller's directory.
fn checked_directory(value: &str, cwd: &Path) -> Result<PathBuf, String> {
    let problem =
        |state: &str| format!("Invalid value for '--checkout': Directory '{value}' {state}");
    let path = cwd.join(value);
    let metadata = (!value.is_empty())
        .then(|| std::fs::metadata(&path).ok())
        .flatten()
        .ok_or_else(|| problem("does not exist."))?;
    if metadata.is_file() {
        return Err(problem("is a file."));
    }
    if std::fs::read_dir(&path).is_err() {
        return Err(problem("is not readable."));
    }
    Ok(path)
}

/// Python's refusal detail: a string `detail` as sent, any other JSON detail (or the whole
/// object) as compact JSON, else the body text. A server error shows only its reason phrase.
pub(super) fn refusal_detail(reply: OperatorReply) -> String {
    if reply.status.is_server_error() {
        return reply
            .status
            .canonical_reason()
            .unwrap_or("Server Error")
            .to_owned();
    }
    let detail = match reply.body {
        Some(Value::Object(mut body)) => match body.remove("detail") {
            Some(Value::String(detail)) => detail,
            Some(detail) => detail.to_string(),
            None => Value::Object(body).to_string(),
        },
        _ => reply.text,
    };
    escape_terminal_text(&detail).into_owned()
}

fn render(body: Option<&Value>, root: &str) -> Option<String> {
    let body = body?.as_object()?;
    let session = body.get("session_id")?.as_str()?;
    let mut approvals = body
        .get("approvals")?
        .as_object()?
        .iter()
        .map(|(path, fingerprint)| match fingerprint {
            Value::Null => Some((path, "")),
            Value::String(fingerprint) => Some((path, fingerprint.as_str())),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    approvals.sort_unstable_by_key(|(path, _)| *path);
    let cleared = strings(body.get("cleared_overlaps")?)?;
    let mut released = body
        .get("released_calls")?
        .as_object()?
        .iter()
        .map(|(owner, calls)| Some((owner, strings(calls)?)))
        .collect::<Option<Vec<_>>>()?;
    released.sort_unstable_by_key(|(owner, _)| *owner);

    let mut text = format!(
        "Approved for session {} in {}:\n",
        escape_terminal_text(session),
        escape_terminal_text(root)
    );
    for (path, fingerprint) in approvals {
        let fingerprint = if fingerprint.is_empty() {
            "absent"
        } else {
            fingerprint
        };
        let _ = writeln!(
            text,
            "  {} ({})",
            escape_terminal_text(path),
            escape_terminal_text(fingerprint)
        );
    }
    for path in cleared {
        let _ = writeln!(
            text,
            "  cleared overlap record: {}",
            escape_terminal_text(path)
        );
    }
    for (owner, calls) in released {
        let calls: Vec<_> = calls.into_iter().map(escape_terminal_text).collect();
        let _ = writeln!(
            text,
            "  released in-flight calls of ended session {}: {}",
            escape_terminal_text(owner),
            calls.join(", ")
        );
    }
    Some(text)
}

fn strings(value: &Value) -> Option<Vec<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}

pub(super) fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}
