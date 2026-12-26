//! What every code-index job that runs the installed `gcode` as a child shares: the output
//! caps, the deadline, the failure classifier and redaction. Moved unchanged from
//! [`super::sync_hub`], which re-exports the public items; see its module docs for the
//! named differences from Python they carry.

use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::child::{
    Captured, Cleanup, RunOutcome, RunSpec, Watchdog, run_blocking_cancellable,
};
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use serde_json::Value;

use super::sync::{FailureKind, ProjectionFailure};

/// The stdout bytes kept from one child; its JSON result is a few hundred bytes.
pub const STDOUT_CAP: usize = 1 << 20;
/// The stderr bytes kept from one child, from its end, where the final error block is.
pub const STDERR_CAP: usize = 64 << 10;

/// `timeout` from now, halved until it fits the clock.
pub(super) fn run_child(binary: &Path, spec: RunSpec<'_>, timeout: Duration) -> RunOutcome {
    if !super::run::admit_child() {
        return RunOutcome::Cancelled {
            capture: Captured::default(),
            cleanup: Cleanup::Confirmed,
        };
    }
    // Only the managed directory is trusted to supply the watchdog. Standalone
    // callers may supply a different gcode executable for an isolated run.
    let watchdog = native_bin_dir()
        .filter(|dir| binary == dir.join(native_bin_name("gcode")))
        .map(|dir| Watchdog::new(dir.join(native_bin_name("gdaemon"))));
    run_blocking_cancellable(spec, deadline(timeout), super::run::worker_stop(), watchdog)
}

pub(super) fn deadline(timeout: Duration) -> Instant {
    let now = Instant::now();
    let mut budget = timeout;
    loop {
        if let Some(deadline) = now.checked_add(budget) {
            return deadline;
        }
        budget /= 2;
    }
}

const CONFIG_UNAVAILABLE: &str =
    "daemon effective config request failed: daemon could not be reached";
const CONFIG_TIMEOUT: &str = "daemon could not be reached (timeout)";
const EMBEDDING_CONFIG_UNAVAILABLE: &str =
    "embedding config is required for vector lifecycle commands";
const HUB_HANDSHAKE_TIMEOUT: &str = "did not answer the startup handshake";
const EMBEDDING_TRANSPORT: [&str; 2] = ["ai transport failed", "embedding response was invalid"];
const FALKOR_TRANSPORT: [&str; 5] = [
    "os error 35",
    "resource temporarily unavailable",
    "would block",
    "query timed out",
    "max execution time",
];
const CHECKOUT_ERRORS: [&str; 2] = ["checkout_required", "checkout_mismatch"];

/// The final error block of trimmed stderr: from the last line that starts with `Error: ` to
/// the end, else the last non-empty line.
pub(super) fn final_error_block(stderr: &str) -> &str {
    let mut start = None;
    let mut offset = 0;
    for line in stderr.split_inclusive('\n') {
        if line.starts_with("Error: ") {
            start = Some(offset);
        }
        offset += line.len();
    }
    match start {
        Some(start) => &stderr[start..],
        None => stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(""),
    }
}

/// Python's `_INDEXED_FILE_NOT_FOUND_PATTERN`:
/// ``indexed file `([^`]+)` was not found for project (\S+)``.
fn indexed_file_not_found(text: &str) -> Option<(String, String)> {
    const HEAD: &str = "indexed file `";
    const MIDDLE: &str = "` was not found for project ";
    let mut rest = text;
    while let Some(at) = rest.find(HEAD) {
        rest = &rest[at + HEAD.len()..];
        let end = rest.find('`')?;
        let (file_path, tail) = rest.split_at(end);
        if file_path.is_empty() {
            continue;
        }
        if let Some(tail) = tail.strip_prefix(MIDDLE) {
            let project: String = tail.chars().take_while(|c| !c.is_whitespace()).collect();
            if !project.is_empty() {
                return Some((project, file_path.to_string()));
            }
        }
    }
    None
}

/// Python's `_PROJECT_NOT_FOUND_PATTERN`: `Project '([^']+)' not found`.
fn names_missing_project(text: &str) -> bool {
    text.match_indices("Project '").any(|(at, head)| {
        let rest = &text[at + head.len()..];
        rest.find('\'')
            .is_some_and(|end| end > 0 && rest[end..].starts_with("' not found"))
    })
}

/// Python's `_typed_gcode_error`: the last line that is a JSON object with a string `error`.
pub(super) fn typed_error(text: &str) -> Option<String> {
    text.lines().rev().find_map(|line| {
        let line = line.trim();
        if !line.starts_with('{') {
            return None;
        }
        match serde_json::from_str::<Value>(line).ok()? {
            Value::Object(payload) => payload.get("error")?.as_str().map(str::to_owned),
            _ => None,
        }
    })
}

/// Python's busy test (gcode_errors.py:229-241): busy files, all strings, and nothing
/// completed.
fn is_busy(stdout: &str) -> bool {
    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return false;
    };
    let busy = payload.get("busy_files").and_then(Value::as_array);
    let completed = payload.get("completed_files").and_then(Value::as_array);
    matches!(
        (busy, completed),
        (Some(busy), Some(completed))
            if !busy.is_empty() && busy.iter().all(Value::is_string) && completed.is_empty()
    )
}

/// The failure a non-zero `gcode` exit reports (gcode_errors.py:223-293), with
/// `transient_text` set as sync_worker.py:85-95 reads it.
pub fn classify(exit_code: i32, stdout: &str, stderr: &str) -> ProjectionFailure {
    let block = final_error_block(stderr.trim());
    let lowered = block.to_lowercase();
    let shown = if block.is_empty() {
        "<no stderr>"
    } else {
        block
    };
    let detail = redact(&format!("gcode exited {exit_code}: {shown}"));
    let kind = if exit_code == 3 && is_busy(stdout) {
        FailureKind::Busy
    } else if lowered.contains(CONFIG_UNAVAILABLE) {
        FailureKind::ConfigUnavailable
    } else if let Some((project_id, file_path)) = indexed_file_not_found(block) {
        FailureKind::IndexedFileNotFound {
            project_id,
            file_path,
        }
    } else if names_missing_project(block) {
        FailureKind::ProjectNotFound
    } else {
        match typed_error(block).as_deref() {
            Some("code_project_no_longer_orphaned") => FailureKind::Command,
            Some("timeout") => FailureKind::Timeout,
            Some(code) if CHECKOUT_ERRORS.contains(&code) => FailureKind::ProjectNotFound,
            _ if EMBEDDING_TRANSPORT.iter().any(|sig| lowered.contains(sig)) => {
                FailureKind::EmbeddingTransport
            }
            _ if FALKOR_TRANSPORT.iter().any(|sig| lowered.contains(sig)) => {
                FailureKind::FalkorTransport
            }
            _ => FailureKind::Command,
        }
    };
    let failure = ProjectionFailure::new(kind, detail);
    if [
        EMBEDDING_CONFIG_UNAVAILABLE,
        CONFIG_TIMEOUT,
        HUB_HANDSHAKE_TIMEOUT,
    ]
    .iter()
    .any(|text| lowered.contains(text))
    {
        failure.with_transient_text()
    } else {
        failure
    }
}

/// Key fragments whose `key=value` value is a credential.
const CREDENTIAL_KEYS: [&str; 9] = [
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "credential",
];

/// Ends a URL, a credential value or a bearer token.
fn ends_value(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}' | ',' | ';'
        )
}

/// Text safe for logs and reports: URL userinfo and queries, the values of credential-named
/// `key=value` pairs, and `Bearer` tokens are replaced with `***`.
pub fn redact(text: &str) -> String {
    redact_bearer(&redact_pairs(&redact_urls(text)))
}

fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail.find(ends_value).unwrap_or(tail.len());
        let (url, after) = tail.split_at(end);
        // A password may hold an unescaped `/`, so userinfo ends at the last `@` before
        // any query or fragment, not at the first `/`.
        let userinfo_scope = url.find(['?', '#']).unwrap_or(url.len());
        let url = match url[..userinfo_scope].rfind('@') {
            Some(at) => {
                out.push_str("***@");
                &url[at + 1..]
            }
            None => url,
        };
        let authority_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let (authority, path) = url.split_at(authority_end);
        out.push_str(authority);
        match path.find('?') {
            Some(query) => {
                out.push_str(&path[..query]);
                out.push_str("?***");
            }
            None => out.push_str(path),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn redact_pairs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('=') {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        out.push('=');
        let tail = &tail[1..];
        let key_start = head
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .len();
        let key = head[key_start..].to_ascii_lowercase();
        if CREDENTIAL_KEYS
            .iter()
            .any(|fragment| key.contains(fragment))
        {
            let end = tail
                .find(|c: char| ends_value(c) || c == '&')
                .unwrap_or(tail.len());
            if end > 0 {
                out.push_str("***");
            }
            rest = &tail[end..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn redact_bearer(text: &str) -> String {
    const BEARER: &str = "bearer ";
    let lowered = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, _) in lowered.match_indices(BEARER) {
        let start = at + BEARER.len();
        if start < copied {
            continue;
        }
        let end = text[start..]
            .find(ends_value)
            .map_or(text.len(), |len| start + len);
        if end > start {
            out.push_str(&text[copied..start]);
            out.push_str("***");
            copied = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}
