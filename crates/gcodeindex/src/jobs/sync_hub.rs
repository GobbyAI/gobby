//! The production store and projector of the sync worker ([`super::sync`]).
//!
//! [`HubSyncStore`] adapts the machine's hub rows (`gobby_code::node::hub::job_sync`).
//! [`GcodeCliProjector`] runs the installed `gcode {vector|graph} sync-file` as a child, as
//! Python's gateway does (gcode_gateway.py:194-216, :356-376, :562-578, :628-690). That keeps a
//! busy lock's process exit, the process-wide effective-config cache and an uncancellable call
//! out of the daemon. [`classify`] ports gcode_errors.py:223-293 with sync_worker.py:85-102
//! into a typed [`ProjectionFailure`].
//!
//! Named differences from Python:
//! - No `gcode --version` gate: the installed set is stamped coherent before the daemon starts,
//!   so `--allow-missing-indexed-file` is always passed.
//! - Classification reads the exit status first, then only the final error block of stderr:
//!   from the last line that starts with `Error: ` to the end, else the last non-empty line.
//!   Python matched the whole stderr, so a logged warning could tag an unrelated failure as
//!   config-unavailable. The same block decides `transient_text`.
//! - A child killed by a signal is classified as exit `-signal`, Python's negative
//!   `returncode`.
//! - Captured output is bounded: stdout keeps its first [`STDOUT_CAP`] bytes and stderr its
//!   last [`STDERR_CAP`]. A zero exit whose stdout overflowed the cap is a `Command` failure,
//!   because a cut result cannot prove success.
//! - A JSON value that is not an object, and output that is not JSON at all, are `Command`
//!   failures; Python raised a gateway error that neither store retries.
//! - The file path guard (gcode_errors.py:202-209) refuses a POSIX-absolute path, a drive
//!   path, a UNC path and any `..` segment on either separator before a child starts. A path
//!   that only starts with one `\`, which `PureWindowsPath` calls relative, is also refused.
//! - `--project <root>` stays a separate argument, as Python passes it: roots come from this
//!   machine's own hub rows, and the file path, which can start with `-`, is attached as
//!   `--file=<path>`.
//! - Every failure detail and store error passes [`redact`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_code::node::hub::job_sync::{self, HubError, Pending, SyncFile, SyncHub};
use gobby_core::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
    run_blocking,
};
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use serde_json::Value;

use super::sync::{
    FailureKind, IndexedFile, IndexedProject, PendingQuery, PinnedFile, ProjectionFailure,
    Projector, StoreError, SyncStore,
};

/// The stdout bytes kept from one child; its JSON result is a few hundred bytes.
pub const STDOUT_CAP: usize = 1 << 20;
/// The stderr bytes kept from one child, from its end, where the final error block is.
pub const STDERR_CAP: usize = 64 << 10;

/// The machine's sync rows on the hub.
pub struct HubSyncStore {
    hub: SyncHub,
    home: Option<PathBuf>,
}

impl HubSyncStore {
    /// `home` expands a project root that starts with `~`.
    pub fn new(hub: SyncHub, home: Option<PathBuf>) -> Self {
        Self { hub, home }
    }
}

/// A hub failure as the worker reads it: an unreachable hub skips the pass quietly.
fn store_error(error: HubError) -> StoreError {
    match error {
        HubError::Connect(error) => {
            StoreError::PoolUnavailable(redact(&format!("code index hub unavailable: {error:#}")))
        }
        HubError::Statement(error) => StoreError::Other(redact(&format!(
            "code index hub statement failed: {error:#}"
        ))),
    }
}

fn pending(query: PendingQuery) -> Pending {
    Pending {
        limit: query.limit,
        vectors: query.vectors,
        graph: query.graph,
    }
}

fn indexed_file(file: SyncFile) -> IndexedFile {
    IndexedFile {
        id: file.id,
        file_path: file.file_path,
        language: file.language,
        vectors_synced: file.vectors_synced,
        graph_synced: file.graph_synced,
    }
}

impl SyncStore for HubSyncStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        let projects = self
            .hub
            .with(job_sync::list_projects)
            .map_err(store_error)?;
        Ok(projects
            .into_iter()
            .map(|project| IndexedProject {
                id: project.id,
                root: project
                    .root_path
                    .map(|root| expand_root(&root, self.home.as_deref())),
            })
            .collect())
    }

    fn pending_files(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<IndexedFile>, StoreError> {
        let files = self
            .hub
            .with(|conn, machine| {
                job_sync::pending_files(conn, machine, project_id, pending(query))
            })
            .map_err(store_error)?;
        Ok(files.into_iter().map(indexed_file).collect())
    }

    fn pending_pins(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<PinnedFile>, StoreError> {
        let pins = self
            .hub
            .with(|conn, machine| job_sync::pending_pins(conn, machine, project_id, pending(query)))
            .map_err(store_error)?;
        Ok(pins
            .into_iter()
            .map(|pin| PinnedFile {
                file: indexed_file(pin.file),
                vectors: pin.vectors,
                graph: pin.graph,
            })
            .collect())
    }

    fn get_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<IndexedFile>, StoreError> {
        let file = self
            .hub
            .with(|conn, machine| job_sync::get_file(conn, machine, project_id, file_path))
            .map_err(store_error)?;
        Ok(file.map(indexed_file))
    }

    fn mark_vector_attempted(&self, file_id: &str) -> Result<(), StoreError> {
        self.hub
            .with(|conn, _| job_sync::mark_vector_attempted(conn, file_id))
            .map(drop)
            .map_err(store_error)
    }

    fn mark_graph_attempted(&self, file_id: &str) -> Result<(), StoreError> {
        self.hub
            .with(|conn, _| job_sync::mark_graph_attempted(conn, file_id))
            .map(drop)
            .map_err(store_error)
    }

    fn requeue_vector(&self, file_id: &str) -> Result<(), StoreError> {
        self.hub
            .with(|conn, _| job_sync::requeue_vector(conn, file_id))
            .map(drop)
            .map_err(store_error)
    }

    fn requeue_graph(&self, file_id: &str) -> Result<(), StoreError> {
        self.hub
            .with(|conn, _| job_sync::requeue_graph(conn, file_id))
            .map(drop)
            .map_err(store_error)
    }

    fn mark_graph_synced(&self, file: &IndexedFile) -> Result<(), StoreError> {
        self.hub
            .with(|conn, _| job_sync::mark_graph_synced(conn, &file.id, &file.language))
            .map(drop)
            .map_err(store_error)
    }

    fn purge_missing_project(&self, project_id: &str, _root: &Path) -> Result<(), StoreError> {
        self.hub
            .with(|conn, machine| job_sync::purge_project(conn, machine, project_id))
            .map(drop)
            .map_err(store_error)
    }
}

/// Python's `Path(root).expanduser()` (sync_worker.py:395-398): a leading `~` component
/// becomes `home`; any other root, and a `~` with no home, is kept as written. No resolve.
pub fn expand_root(root_path: &str, home: Option<&Path>) -> PathBuf {
    match (home, root_path.strip_prefix('~')) {
        (Some(home), Some("")) => home.to_path_buf(),
        (Some(home), Some(rest)) if rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(root_path),
    }
}

/// Runs the installed `gcode` per file under the projection timeout.
pub struct GcodeCliProjector {
    binary: PathBuf,
    overlay: ProviderEnvironment,
}

impl GcodeCliProjector {
    /// `overlay` is laid over the daemon's environment for each child, as Python's managed
    /// launch merges its grant environment; nothing secret goes on the command line.
    pub fn new(binary: PathBuf, overlay: ProviderEnvironment) -> Self {
        Self { binary, overlay }
    }

    /// The installed `gcode`: the managed binary directory gdaemon reads, `None` without a
    /// home.
    pub fn installed(overlay: ProviderEnvironment) -> Option<Self> {
        let binary = native_bin_dir()?.join(native_bin_name("gcode"));
        Some(Self::new(binary, overlay))
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    fn sync_file(
        &self,
        store: &str,
        root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        if let Some(reason) = refused_file_path(file_path) {
            return Err(ProjectionFailure::new(
                FailureKind::Command,
                format!("Invalid file_path: {reason}"),
            ));
        }
        let cwd = std::env::current_dir().map_err(|_| {
            ProjectionFailure::new(
                FailureKind::Unavailable,
                "the daemon has no working directory",
            )
        })?;
        let child = ChildSpec::new(self.binary.as_os_str(), cwd)
            .args([
                store.into(),
                "sync-file".into(),
                format!("--file={file_path}").into(),
                "--project".into(),
                root.as_os_str().to_owned(),
                "--allow-missing-indexed-file".into(),
                "--format".into(),
                "json".into(),
            ])
            .env(
                std::env::vars_os().collect(),
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay: self.overlay.clone(),
                },
            );
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: Capture::Head(STDOUT_CAP),
            stderr: Capture::Tail(STDERR_CAP),
            leader_exit: LeaderExit::AwaitEof,
        };
        let (code, capture) = match run_blocking(spec, deadline(timeout)) {
            RunOutcome::Exited { code, capture, .. } => (code, capture),
            RunOutcome::Signaled {
                signal, capture, ..
            } => (-signal, capture),
            RunOutcome::TimedOut { capture, .. } => {
                let stderr = String::from_utf8_lossy(&capture.stderr);
                let block = final_error_block(stderr.trim());
                let mut detail = format!("gcode {store} sync-file timed out after {timeout:?}");
                if !block.is_empty() {
                    detail = format!("{detail}; stderr tail: {block}");
                }
                return Err(ProjectionFailure::new(
                    FailureKind::Timeout,
                    redact(&detail),
                ));
            }
            RunOutcome::SpawnFailed(error) => {
                return Err(ProjectionFailure::new(
                    FailureKind::Unavailable,
                    format!("gcode could not run: {error}"),
                ));
            }
            RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
                return Err(ProjectionFailure::new(
                    FailureKind::Command,
                    format!("gcode {store} sync-file was stopped before it finished"),
                ));
            }
        };
        let stdout = String::from_utf8_lossy(&capture.stdout);
        if code != 0 {
            return Err(classify(
                code,
                &stdout,
                &String::from_utf8_lossy(&capture.stderr),
            ));
        }
        if let Some(error) = capture.io {
            return Err(ProjectionFailure::new(
                FailureKind::Command,
                format!("gcode {store} sync-file output was lost: {error}"),
            ));
        }
        if capture.stdout_total > capture.stdout.len() as u64 {
            return Err(ProjectionFailure::new(
                FailureKind::Command,
                format!(
                    "gcode {store} sync-file printed {} bytes, past the {STDOUT_CAP}-byte cap",
                    capture.stdout_total
                ),
            ));
        }
        check_success(store, &stdout)
    }
}

impl Projector for GcodeCliProjector {
    fn sync_vector(
        &self,
        root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        self.sync_file("vector", root, file_path, timeout)
    }

    fn sync_graph(
        &self,
        root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        self.sync_file("graph", root, file_path, timeout)
    }
}

/// `timeout` from now, halved until it fits the clock.
fn deadline(timeout: Duration) -> Instant {
    let now = Instant::now();
    let mut budget = timeout;
    loop {
        if let Some(deadline) = now.checked_add(budget) {
            return deadline;
        }
        budget /= 2;
    }
}

/// Why `file_path` may not reach `gcode` (gcode_errors.py:202-209), or `None`.
fn refused_file_path(file_path: &str) -> Option<&'static str> {
    let bytes = file_path.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    if file_path.starts_with(['/', '\\']) || drive {
        return Some("value must not be an absolute path");
    }
    if file_path.split(['/', '\\']).any(|segment| segment == "..") {
        return Some("value must not contain '..' segments");
    }
    None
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
fn final_error_block(stderr: &str) -> &str {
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
fn typed_error(text: &str) -> Option<String> {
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

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// A zero exit's verdict (sync_worker.py:756-766, gcode_gateway.py:562-578): a skip and a
/// clean result are `Ok`; output that is not a JSON object, and a degraded, failed, busy or
/// error result, are `Command` failures.
pub fn check_success(store: &str, stdout: &str) -> Result<(), ProjectionFailure> {
    let incomplete = |detail: &str| {
        ProjectionFailure::new(
            FailureKind::Command,
            redact(&format!("gcode {store} sync-file incomplete: {detail}")),
        )
    };
    let result = match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(Value::Object(result)) => result,
        Ok(_) => return Err(incomplete("gcode returned JSON that was not an object")),
        Err(_) => return Err(incomplete("gcode returned invalid JSON")),
    };
    let status = result.get("status").and_then(Value::as_str);
    let failed = result.get("success") == Some(&Value::Bool(false))
        || matches!(status, Some("degraded" | "failed" | "error" | "busy"))
        || result.get("degraded").is_some_and(truthy)
        || result.get("error").is_some_and(truthy);
    if !failed {
        return Ok(());
    }
    let shown = |key: &str| {
        result
            .get(key)
            .filter(|value| truthy(value))
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
    };
    let detail = shown("error")
        .or_else(|| shown("status"))
        .unwrap_or_else(|| "degraded projection".to_string());
    Err(incomplete(&detail))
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
        let authority_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let (authority, path) = url.split_at(authority_end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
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
