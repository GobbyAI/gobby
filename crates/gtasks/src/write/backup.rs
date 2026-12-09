//! Task JSONL backup and restore (`sync/tasks.py:344-815`, `sync/jsonl_io.py:15-80`).
//!
//! The public tools write and read only the authorized project's default hub path
//! (`<home>/backups/<project-uuid>/tasks.jsonl`). The explicit path is for the non-public
//! command-line core, whose delivery stays with Python.

use std::path::{Path, PathBuf};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::WriteError;

/// The machine-local backup file of a project (`sync/jsonl_io.py:15-17`).
pub fn project_backup_path(home: &Path, project_id: Uuid) -> PathBuf {
    home.join("backups")
        .join(project_id.to_string())
        .join("tasks.jsonl")
}

/// Which file a backup writes or a restore reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupFile<'a> {
    /// The project's default hub path, the only file the public tools use.
    Default,
    /// A validated path from the command-line core.
    Explicit(&'a Path),
}

/// Writes the project's live tasks, dependencies and attestation histories as
/// deterministic JSONL under the export lock with atomic replacement
/// (`TaskBackupManager.backup`, `sync/tasks.py:367-450`). Returns the task count.
pub async fn backup(
    pool: &Pool,
    home: &Path,
    project_id: Uuid,
    file: BackupFile<'_>,
) -> Result<u64, WriteError> {
    let _ = (pool, home, project_id, file);
    Err(WriteError::NotImplemented("backup"))
}

/// Restores the project's tasks from its backup without destroying rows or evidence: an
/// existing row changes only when the imported timestamp is newer, and attestation
/// histories reconcile independently (`TaskBackupManager.restore`,
/// `sync/tasks.py:452-815`). A missing file is [`WriteError::BackupMissing`]. Returns the
/// restored task count.
pub async fn restore(
    pool: &Pool,
    home: &Path,
    project_id: Uuid,
    file: BackupFile<'_>,
) -> Result<u64, WriteError> {
    let _ = (pool, home, project_id, file);
    Err(WriteError::NotImplemented("restore"))
}
