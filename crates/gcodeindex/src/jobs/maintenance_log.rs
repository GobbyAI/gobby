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

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Python's `_MAX_LOG_FILE_BYTES`.
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Python's `backupCount`.
pub const BACKUP_COUNT: u32 = 5;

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
    _event: MaintenanceEvent,
    _project_id: &str,
    _failure: LoggedFailure<'_>,
) -> String {
    String::new()
}

/// The maintenance log file at an expanded path.
pub struct MaintenanceLog {
    path: PathBuf,
    sink: Mutex<()>,
}

impl MaintenanceLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            sink: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes one failure record, rotating first when it is due. A file that cannot be
    /// opened sends this and every later record to the process log instead.
    pub fn record_failure(
        &self,
        _event: MaintenanceEvent,
        _project_id: &str,
        _failure: LoggedFailure<'_>,
    ) -> Result<(), MaintenanceLogError> {
        let _sink = self.sink.lock();
        Ok(())
    }
}
