use std::{collections::HashSet, path::Path};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{store::MemoryStore, write::policy::py_strip};

use super::{Error, Result};

pub(crate) async fn restore(store: &MemoryStore, path: &Path) -> Result<usize> {
    let path = path.to_owned();
    let records = tokio::task::spawn_blocking(move || load(&path)).await??;
    Ok(store.restore_records(&records).await?)
}

fn load(path: &Path) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(path)?;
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
