//! Task JSONL backup and restore (`sync/tasks.py:344-815`, `sync/jsonl_io.py:15-80`).
//!
//! The public tools write and read only the authorized project's default hub path
//! (`<home>/backups/<project-uuid>/tasks.jsonl`). The local command can supply an explicit
//! destination and can include every project.

use std::collections::HashMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use gobby_core::durable_file::{durable_replace, exclusive_file_lock};
use gobby_core::files_home::{FilesHome, FilesHomeError, RelPath};
use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

mod load;
mod restore;

use super::WriteError;
use super::task_history;
use crate::model::{optional, task_projections};
use crate::query::projected_state;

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

impl BackupFile<'_> {
    fn path(self, home: &Path, project_id: Uuid) -> PathBuf {
        match self {
            Self::Default => project_backup_path(home, project_id),
            Self::Explicit(path) => path.to_path_buf(),
        }
    }
}

/// Writes the project's live tasks, dependencies and attestation histories as
/// deterministic JSONL under the export lock with atomic replacement
/// (`TaskBackupManager.backup`, `sync/tasks.py:367-450`). Returns the task count. Every
/// failure is [`WriteError::Backup`] carrying the cause's text, as Python wraps it.
pub async fn backup(
    pool: &Pool,
    home: &Path,
    project_id: Uuid,
    file: BackupFile<'_>,
) -> Result<u64, WriteError> {
    let target = file.path(home, project_id);
    backup_to_path(pool, Some(project_id), &target).await
}

/// Write a local operator backup. An absent project includes tasks from every project.
pub async fn backup_to_path(
    pool: &Pool,
    project_id: Option<Uuid>,
    target: &Path,
) -> Result<u64, WriteError> {
    let client = pool.get().await.map_err(failed)?;
    let content = backup_content(&client, project_id).await?;
    let count = content.len() as u64;
    let bytes = content.concat().into_bytes();
    let target = target.to_owned();
    tokio::task::spawn_blocking(move || {
        let _lock = exclusive_file_lock(&target)?;
        durable_replace(&target, &bytes, 0o600)
    })
    .await
    .map_err(failed)?
    .map_err(failed)?;
    Ok(count)
}

/// One JSONL line per task, sorted by id.
async fn backup_content(
    client: &Client,
    project_id: Option<Uuid>,
) -> Result<Vec<String>, WriteError> {
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state FROM tasks t
         WHERE $1::uuid IS NULL OR t.project_id = $1",
        projected_state()
    );
    let rows = client.query(&sql, &[&project_id]).await.map_err(failed)?;
    let mut dependencies: HashMap<String, Vec<String>> = HashMap::new();
    for row in client
        .query(
            "SELECT d.task_id::text, d.depends_on::text FROM task_dependencies d
             JOIN tasks t ON t.id = d.task_id WHERE $1::uuid IS NULL OR t.project_id = $1",
            &[&project_id],
        )
        .await
        .map_err(failed)?
    {
        let task: String = row.try_get(0).map_err(failed)?;
        let depends_on: String = row.try_get(1).map_err(failed)?;
        dependencies.entry(task).or_default().push(depends_on);
    }
    let mut records = Vec::with_capacity(rows.len());
    for row in &rows {
        let (full, _) = task_projections(row).map_err(failed)?;
        let id = full["id"].as_str().unwrap_or_default().to_owned();
        let attestations = task_history::records(client, &id).await.map_err(failed)?;
        let mut deps = dependencies.remove(&id).unwrap_or_default();
        deps.sort();
        let record = backup_record(row, &full, deps, attestations)?;
        records.push((id, record));
    }
    records.sort_by(|left, right| left.0.cmp(&right.0));
    records
        .into_iter()
        .map(|(_, record)| {
            dumps(&Json::from(&record), PYTHON)
                .map(|line| line + "\n")
                .map_err(|error| failed(format!("{error:?}")))
        })
        .collect()
}

/// The backup record of one task, in Python's key order (`sync/tasks.py:392-438`).
fn backup_record(
    row: &Row,
    full: &Value,
    deps_on: Vec<String>,
    attestations: Vec<Value>,
) -> Result<Value, WriteError> {
    let stamp = |column: &str| -> Result<Value, WriteError> {
        Ok(json!(
            optional::<DateTime<Utc>>(row, column)
                .map_err(failed)?
                .map(normalize_timestamp)
        ))
    };
    let closed_at = stamp("closed_at")?;
    let escalated_at = stamp("escalated_at")?;
    let mut state = full["state"].as_object().cloned().unwrap_or_default();
    // Labels can project a hold without owning an intrinsic hold field.
    state.insert(
        "hold_state".into(),
        json!(optional::<String>(row, "hold_state").map_err(failed)?),
    );
    state.insert("closed_at".into(), closed_at.clone());
    state.insert("escalated_at".into(), escalated_at.clone());
    state.insert("follow_up_at".into(), stamp("follow_up_at")?);
    // Link order is meaningful: the last commit is the task's tip.
    let mut commits: Vec<Value> = Vec::new();
    for commit in full["commits"].as_array().into_iter().flatten() {
        if !commits.contains(commit) {
            commits.push(commit.clone());
        }
    }
    let labels = match &full["labels"] {
        Value::Array(labels) if !labels.is_empty() => Value::Array(labels.clone()),
        _ => Value::Null,
    };
    let review_status = match &full["review_status"] {
        Value::String(status) if !status.is_empty() => json!(status),
        _ => json!("pending"),
    };
    let mut record = Map::new();
    let mut put = |key: &str, value: Value| {
        record.insert(key.to_owned(), value);
    };
    put("id", full["id"].clone());
    put("title", full["title"].clone());
    put("description", full["description"].clone());
    put("state", Value::Object(state));
    put("priority", full["priority"].clone());
    put("task_type", full["task_type"].clone());
    put("created_at", stamp("created_at")?);
    put("updated_at", stamp("updated_at")?);
    put("project_id", full["project_id"].clone());
    put("parent_id", full["parent_task_id"].clone());
    put(
        "created_in_session_id",
        full["created_in_session_id"].clone(),
    );
    put(
        "claimed_by_session_id",
        full["claimed_by_session_id"].clone(),
    );
    put("deps_on", json!(deps_on));
    put("commits", Value::Array(commits));
    put("closed_at", closed_at);
    put("closed_reason", full["closed_reason"].clone());
    put("closed_in_session_id", full["closed_in_session_id"].clone());
    put("closed_commit_sha", full["closed_commit_sha"].clone());
    put("labels", labels);
    put(
        "review",
        json!({
            "status": review_status,
            "feedback": full["review_feedback"],
            "fail_count": full["review_fail_count"],
            "epoch": full["review_epoch"],
            "criteria": full["validation_criteria"],
            "override_reason": full["validation_override_reason"],
        }),
    );
    put("attestations", Value::Array(attestations));
    put("category", full["category"].clone());
    put("start_date", full["start_date"].clone());
    put("due_date", full["due_date"].clone());
    put("escalated_at", escalated_at);
    put("escalation_reason", full["escalation_reason"].clone());
    put("seq_num", full["seq_num"].clone());
    put("path_cache", full["path_cache"].clone());
    Ok(Value::Object(record))
}

/// `_normalize_timestamp` (`sync/tasks.py:63-87`): microseconds and a `+00:00` suffix.
fn normalize_timestamp(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
}

fn failed(error: impl Display) -> WriteError {
    WriteError::Backup(error.to_string())
}

/// Restores the project's tasks from its backup without destroying rows or evidence: an
/// existing row changes only when the imported timestamp is newer, and attestation
/// histories reconcile independently (`TaskBackupManager.restore`,
/// `sync/tasks.py:452-815`). A missing file is [`WriteError::BackupMissing`]. Returns the
/// restored task count.
///
/// The file is read only through a held owner-private root (`files_home`): the gobby home for
/// the default file, the containing directory for an explicit one. Every component below the
/// root is opened without following a symlink, and only a regular file with one link is read,
/// so the reader is the descriptor whose identity was checked. Only processes running as the
/// daemon's uid can write under such a root. Python reads the path as given.
pub async fn restore(
    pool: &Pool,
    home: &Path,
    project_id: Uuid,
    file: BackupFile<'_>,
) -> Result<u64, WriteError> {
    let path = file.path(home, project_id);
    let (root, relative) = match file {
        BackupFile::Default => (
            home.to_path_buf(),
            format!("backups/{project_id}/tasks.jsonl"),
        ),
        BackupFile::Explicit(explicit) => {
            let (Some(parent), Some(name)) = (explicit.parent(), explicit.file_name()) else {
                return Err(WriteError::Restore(format!(
                    "Task backup path {} names no file",
                    explicit.display()
                )));
            };
            (parent.to_path_buf(), name.to_string_lossy().into_owned())
        }
    };
    let records = tokio::task::spawn_blocking(move || {
        let refused = |error: FilesHomeError| match error {
            FilesHomeError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                WriteError::BackupMissing(path.clone())
            }
            error => WriteError::Restore(format!(
                "Task backup {} is not admitted: {error}",
                path.display()
            )),
        };
        let relative = RelPath::new(&relative).map_err(&refused)?;
        let admitted = FilesHome::hold(&root)
            .and_then(|held| held.open_read(&relative))
            .map_err(&refused)?;
        load::load(admitted.get(), project_id)
    })
    .await
    .map_err(|error| WriteError::Restore(error.to_string()))??;
    restore::restore(pool, project_id, &records).await
}
