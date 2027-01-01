use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::{
    mark_due::Scheduled,
    store::{MemoryStore, StoreError},
    write::{
        policy::py_strip,
        projection,
        store::{RestoreScope, Restored, Scope, restore_backup_records},
    },
};

use super::{Error, Result};

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct MemoryRestoreError(Error);

impl MemoryRestoreError {
    pub(crate) fn rejected(&self) -> bool {
        matches!(self.0, Error::Store(StoreError::Rejected(_)))
    }
}

/// A snapshot validated before the one-shot acquires write authority.
pub struct PreparedMemoryRestore(Vec<Value>);

impl PreparedMemoryRestore {
    pub fn read(path: &Path) -> std::result::Result<Self, MemoryRestoreError> {
        load(path).map(Self).map_err(MemoryRestoreError)
    }

    pub(crate) fn parse(text: &str) -> std::result::Result<Self, MemoryRestoreError> {
        load_records(text).map(Self).map_err(MemoryRestoreError)
    }

    pub async fn apply(self, pool: Arc<Pool>) -> std::result::Result<usize, MemoryRestoreError> {
        let (count, _) = restore_backup_records(pool, &self.0, None)
            .await
            .map_err(Error::from)
            .map_err(MemoryRestoreError)?;
        Ok(count)
    }

    pub(crate) async fn apply_live(
        self,
        state: Arc<OnceLock<MemoryStore>>,
    ) -> std::result::Result<usize, MemoryRestoreError> {
        restore_live(state, RestoreInput::Prepared(self), None)
            .await
            .map_err(MemoryRestoreError)
    }
}

pub(crate) async fn restore(state: Arc<OnceLock<MemoryStore>>, path: &Path) -> Result<usize> {
    restore_with_scope(state, path, None).await
}

pub(crate) async fn restore_with_scope(
    state: Arc<OnceLock<MemoryStore>>,
    path: &Path,
    scope: Option<RestoreScope>,
) -> Result<usize> {
    restore_live(state, RestoreInput::File(path.to_owned()), scope).await
}

enum RestoreInput {
    File(PathBuf),
    Prepared(PreparedMemoryRestore),
}

async fn restore_live(
    state: Arc<OnceLock<MemoryStore>>,
    input: RestoreInput,
    scope: Option<RestoreScope>,
) -> Result<usize> {
    // A dropped caller must not abandon reconciliation after the SQL commit.
    tokio::spawn(gobby_core::postgres_pool::FenceCapture::carry(async move {
        let result = restore_owned(state, input, scope).await;
        if result.is_err() {
            tracing::warn!("Memory backup restore failed");
        }
        result
    }))
    .await?
}

async fn restore_owned(
    state: Arc<OnceLock<MemoryStore>>,
    input: RestoreInput,
    scope: Option<RestoreScope>,
) -> Result<usize> {
    let store = state
        .get()
        .ok_or(StoreError::Projection("restore store unavailable"))?;
    let records = match input {
        RestoreInput::File(path) => tokio::task::spawn_blocking(move || load(&path)).await??,
        RestoreInput::Prepared(prepared) => prepared.0,
    };
    let (count, winners) = store.restore_records_with_outcomes(&records, scope).await?;

    // Each projector can hold a memory lock session and a second pool connection.
    let concurrency = (store.pool().status().max_size / 2).clamp(1, 8);
    let mut winners = winners.into_iter();
    let mut tasks = tokio::task::JoinSet::new();
    let mut first_error = None;
    let mut wakes = Vec::new();
    loop {
        while tasks.len() < concurrency {
            let Some((id, outcome)) = winners.next() else {
                break;
            };
            let state = Arc::clone(&state);
            tasks.spawn(async move {
                let store = state
                    .get()
                    .ok_or(StoreError::Projection("restore store unavailable"))?;
                reconcile(store, id, outcome).await
            });
        }
        let Some(result) = tasks.join_next().await else {
            break;
        };
        match result.map_err(Error::from).and_then(|outcome| outcome) {
            Ok(wake) => wakes.extend(wake),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    // Python awaits every write mark-due it scheduled before the restore returns
    // (src/gobby/sync/memories.py:240-253). Each wake logs its own failure.
    for wake in wakes {
        let _ = wake.await;
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(count),
    }
}

/// Reconcile one winner's projections, then start its write mark-due when it was created or
/// reactivated.
async fn reconcile(
    store: &MemoryStore,
    id: Uuid,
    outcome: Restored,
) -> Result<Option<JoinHandle<()>>> {
    let Some(mut record) = store.get(&id.to_string(), None).await? else {
        return Ok(None);
    };
    let wake = store.mark_due_wake(&record, outcome.wake_outcome());
    let scope = Scope {
        project_id: record["project_id"]
            .as_str()
            .ok_or(StoreError::Projection("restore record missing project"))?
            .to_owned(),
        is_global: record["is_global"]
            .as_bool()
            .ok_or(StoreError::Projection("restore record missing global flag"))?,
    };
    projection::reconcile(store, &mut record, Some(&scope), false).await;
    Ok(wake.and_then(Scheduled::start))
}

fn load(path: &Path) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(path)?;
    load_records(&text)
}

fn load_records(text: &str) -> Result<Vec<Value>> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    for (index, raw) in text.lines().enumerate() {
        if py_strip(raw).is_empty() {
            continue;
        }
        let line = index + 1;
        let invalid = |reason| Error::Invalid { line, reason };
        let mut record: Value = serde_json::from_str(raw).map_err(|_| invalid("invalid JSON"))?;
        if !record.is_object() || record.get("_deleted").is_some() {
            return Err(invalid("record must be a memory object"));
        }
        for field in ["id", "project_id", "source_id", "source_task_id"] {
            if record[field].is_null() && matches!(field, "source_id" | "source_task_id") {
                continue;
            }
            let id = record[field]
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or_else(|| invalid("invalid UUID"))?;
            record[field] = json!(id.to_string());
            if field == "id" && !seen.insert(id) {
                return Err(invalid("duplicate memory ID"));
            }
        }
        if !record["content"]
            .as_str()
            .is_some_and(|content| !py_strip(content).is_empty())
        {
            return Err(invalid("content must be non-empty"));
        }
        if !matches!(
            record["type"].as_str(),
            Some("fact" | "preference" | "pattern" | "context")
        ) {
            return Err(invalid("invalid memory type"));
        }
        if !record["tags"].is_null()
            && !record["tags"]
                .as_array()
                .is_some_and(|tags| tags.iter().all(Value::is_string))
        {
            return Err(invalid("tags must be a list of strings"));
        }
        if record.get("source").is_some()
            && !matches!(record["source"].as_str(), Some("user" | "agent"))
        {
            return Err(invalid("source must be user or agent"));
        }
        if !record["is_global"].is_boolean() {
            return Err(invalid("is_global must be a boolean"));
        }
        for field in ["rationale", "created_by_agent"] {
            if !record[field].is_null() && !record[field].is_string() {
                return Err(invalid("invalid optional text"));
            }
        }
        for field in ["created_at", "updated_at"] {
            let timestamp = record[field]
                .as_str()
                .and_then(parse_timestamp)
                .ok_or_else(|| invalid("invalid timestamp"))?;
            record[field] = json!(timestamp.to_rfc3339());
        }
        records.push(record);
    }
    Ok(records)
}

fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Some(timestamp.with_timezone(&Utc));
    }
    for pattern in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(timestamp) = NaiveDateTime::parse_from_str(value, pattern) {
            return Some(timestamp.and_utc());
        }
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|timestamp| timestamp.and_utc())
}
