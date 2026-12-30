//! The dedicated rotating maintenance log: the port of `log_gcode_maintenance_exception` and
//! its writer (src/gobby/code_index/maintenance_log.py:65-119), called where the orphan
//! sweep's clear or purge fails (maintenance.py:427-438, :448-460).
//!
//! One record is one line of JSON in Python's `json.dumps(payload, sort_keys=True)` form:
//! sorted keys, `", "` and `": "` separators, non-ASCII escaped as `\uXXXX`. The file
//! rotates as `RotatingFileHandler(maxBytes=5 MiB, backupCount=5)` does: before a write that
//! would bring a non-empty file to the limit, `.1` to `.4` move up one, `.5` is dropped and
//! the file becomes `.1`. A record over the limit is refused. When the file cannot be
//! opened the records go to the process log at warning level, as Python's fallback logger.
//!
//! Rust has no exception class or traceback. `exception_type` names the failed step's error
//! kind, and `exception` is the traceback's final line, `"<type>: <message>\n"`. The message
//! is redacted before it is written.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use super::child::redact;
use super::sync::{FailureKind, ProjectionFailure};

/// Python's `_MAX_LOG_FILE_BYTES`.
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Python's `backupCount`.
pub const BACKUP_COUNT: u32 = 5;

// Prune and nightly repair can write the same rotating log through different instances.
static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The sweep step whose failure a record reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceEvent {
    /// The orphan's launch or one of its projection clears failed.
    OrphanProjectionCleanup,
    /// The orphan's hub purge failed.
    OrphanPurge,
}

impl MaintenanceEvent {
    pub fn name(self) -> &'static str {
        match self {
            Self::OrphanProjectionCleanup => "orphan_projection_cleanup",
            Self::OrphanPurge => "orphan_purge",
        }
    }
}

/// One failure as the log records it: the error kind and its message.
#[derive(Debug, Clone, Copy)]
pub struct LoggedFailure<'a> {
    pub kind: &'a str,
    pub message: &'a str,
}

/// Python's `MaintenanceLogRecordTooLargeError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceLogError {
    TooLarge { size: u64, max: u64 },
}

impl std::fmt::Display for MaintenanceLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { size, max } => write!(
                f,
                "Maintenance log record is too large ({size} emitted UTF-8 bytes exceeds {max} \
                 byte limit)"
            ),
        }
    }
}

impl std::error::Error for MaintenanceLogError {}

/// The record line for one failure, without its terminator, with the message redacted.
pub fn render_failure(
    event: MaintenanceEvent,
    project_id: &str,
    failure: LoggedFailure<'_>,
) -> String {
    let message = redact(failure.message);
    let exception = format!("{}: {message}\n", failure.kind);
    // Sorted by key, as `sort_keys=True` writes them.
    let fields = [
        ("event", event.name()),
        ("exception", exception.as_str()),
        ("exception_message", message.as_str()),
        ("exception_type", failure.kind),
        ("project_id", project_id),
        ("status", "failed"),
    ]
    .map(|(key, value)| format!("\"{key}\": {}", json_string(value)));
    format!("{{{}}}", fields.join(", "))
}

/// `value` as `json.dumps` writes it: everything outside printable ASCII is `\uXXXX`, as
/// UTF-16 surrogate pairs above the basic plane.
fn json_string(value: &str) -> String {
    let quoted = Value::from(value).to_string();
    let mut out = String::with_capacity(quoted.len());
    for c in quoted.chars() {
        if c <= '~' {
            out.push(c);
            continue;
        }
        for unit in c.encode_utf16(&mut [0; 2]) {
            out.push_str(&format!("\\u{unit:04x}"));
        }
    }
    out
}

/// The maintenance log file at an expanded path.
pub struct MaintenanceLog {
    path: PathBuf,
    /// Whether the file could not be opened, so every record goes to the process log.
    fallback: Mutex<bool>,
}

impl MaintenanceLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            fallback: Mutex::new(false),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes one failure record, rotating first when it is due. A file that cannot be
    /// opened sends this and every later record to the process log instead.
    pub fn record_failure(
        &self,
        event: MaintenanceEvent,
        project_id: &str,
        failure: LoggedFailure<'_>,
    ) -> Result<(), MaintenanceLogError> {
        self.record_line(render_failure(event, project_id, failure))
    }

    pub(super) fn record_nightly_repair(
        &self,
        run_id: &str,
        project_id: &str,
        root: &Path,
        duration: Duration,
        result: Result<(), &ProjectionFailure>,
    ) -> Result<(), MaintenanceLogError> {
        let status = match result {
            Ok(()) => "completed",
            Err(error) if error.kind == FailureKind::Timeout => "timed_out",
            Err(_) => "failed",
        };
        let mut line = serde_json::json!({
            "event": "nightly_repair",
            "run_id": run_id,
            "project_id": project_id,
            "root_path": root.to_string_lossy(),
            "duration_seconds": duration.as_secs_f64(),
            "status": status,
        });
        if let Err(error) = result {
            const DETAIL_LIMIT_BYTES: usize = 4096;
            let mut detail = redact(&error.detail);
            let mut end = DETAIL_LIMIT_BYTES.min(detail.len());
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            line["detail"] = Value::String(detail);
        }
        self.record_line(line.to_string())
    }

    fn record_line(&self, mut line: String) -> Result<(), MaintenanceLogError> {
        line.push('\n');
        let size = line.len() as u64;
        if size > MAX_LOG_FILE_BYTES {
            return Err(MaintenanceLogError::TooLarge {
                size,
                max: MAX_LOG_FILE_BYTES,
            });
        }
        let mut fallback = self.fallback.lock().unwrap_or_else(PoisonError::into_inner);
        if !*fallback {
            let _write = LOG_WRITE_LOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let opened = self.open();
            *fallback = opened.is_err();
            match opened.and_then(|file| self.append(file, &line)) {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(
                    "Failed to write code-index maintenance log file: {}",
                    error.kind()
                ),
            }
        }
        tracing::warn!("Code-index maintenance record could not be stored ({size} bytes)");
        Ok(())
    }

    fn open(&self) -> io::Result<File> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
    }

    /// Appends `line`, rotating first when a non-empty file would reach the limit.
    fn append(&self, mut file: File, line: &str) -> io::Result<()> {
        let written = file.metadata()?.len();
        if written > 0 && written + line.len() as u64 >= MAX_LOG_FILE_BYTES {
            drop(file);
            for n in (1..BACKUP_COUNT).rev() {
                rename_if_present(&self.backup(n), &self.backup(n + 1))?;
            }
            rename_if_present(&self.path, &self.backup(1))?;
            file = self.open()?;
        }
        file.write_all(line.as_bytes())
    }

    fn backup(&self, n: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        name.into()
    }
}

fn rename_if_present(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        renamed => renamed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nightly_repair_records_duration_and_bounded_redacted_detail() {
        let dir = tempfile::tempdir().expect("temporary log directory");
        let log = MaintenanceLog::new(dir.path().join("maintenance.jsonl"));
        let failure = ProjectionFailure::new(
            FailureKind::Timeout,
            format!("password=fixture-secret {}", "界".repeat(4096)),
        );
        log.record_nightly_repair(
            "run",
            "project",
            dir.path(),
            Duration::from_millis(1250),
            Err(&failure),
        )
        .expect("write nightly record");

        let line = fs::read_to_string(log.path()).expect("read nightly record");
        let record: Value = serde_json::from_str(&line).expect("valid JSONL record");
        let detail = record["detail"].as_str().expect("failure detail");
        assert_eq!(record["status"], "timed_out");
        assert_eq!(record["duration_seconds"], 1.25);
        assert!((4094..=4096).contains(&detail.len()));
        assert!(detail.ends_with('界'));
        assert!(!line.contains("fixture-secret"));
    }
}
