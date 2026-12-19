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
use std::time::Duration;

use gobby_code::node::hub::job_sync::{self, HubError, Pending, SyncFile, SyncHub};
use gobby_core::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
    run_blocking,
};
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use serde_json::Value;

pub use super::child::{STDERR_CAP, STDOUT_CAP, classify, redact};
use super::child::{deadline, final_error_block};
use super::sync::{
    FailureKind, IndexedFile, IndexedProject, PendingQuery, PinnedFile, ProjectionFailure,
    Projector, StoreError, SyncStore,
};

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
pub(super) fn store_error(error: HubError) -> StoreError {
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
/// becomes `home`, and a leading `~name` that account's passwd home. Any other root, a `~`
/// with no home, and a `~name` with no passwd entry are kept as written; Python 3.13 raises
/// on the last, which would abort the pass. No resolve.
pub fn expand_root(root_path: &str, home: Option<&Path>) -> PathBuf {
    let Some(rest) = root_path.strip_prefix('~') else {
        return PathBuf::from(root_path);
    };
    let (user, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let base = if user.is_empty() {
        home.map(Path::to_path_buf)
    } else {
        named_home(user)
    };
    match base {
        Some(base) => {
            let tail = tail.trim_start_matches('/');
            if tail.is_empty() {
                base
            } else {
                base.join(tail)
            }
        }
        None => PathBuf::from(root_path),
    }
}

#[cfg(unix)]
fn named_home(user: &str) -> Option<PathBuf> {
    gobby_core::files_home::named_account_home(user)
}

#[cfg(not(unix))]
fn named_home(_user: &str) -> Option<PathBuf> {
    None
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
                other => python_repr(other),
            })
    };
    let detail = shown("error")
        .or_else(|| shown("status"))
        .unwrap_or_else(|| "degraded projection".to_string());
    Err(incomplete(&cap_detail(detail)))
}

/// The most bytes of a degraded result's detail kept, a Rust-only bound: Python never capped
/// it, but the detail is logged and stored once per file.
const DETAIL_CAP: usize = 1024;

/// `detail` cut to [`DETAIL_CAP`] bytes on a character boundary, marked when cut.
fn cap_detail(mut detail: String) -> String {
    if detail.len() > DETAIL_CAP {
        let mut end = DETAIL_CAP;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        detail.push_str(" [truncated]");
    }
    detail
}

/// Python's `repr()` of a decoded JSON value, which `str()` matches for every non-string.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_str_repr(text),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", python_str_repr(key), python_repr(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

/// Python's `repr()` of a `str`: single quotes unless the text holds `'` and no `"`.
fn python_str_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let code = u32::from(c);
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else {
                    out.push_str(&format!("\\u{code:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}
