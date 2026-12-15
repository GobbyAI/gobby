//! `TaskBackupManager.restore` (`sync/tasks.py:452-815`) and `restore_attestations`
//! (`tasks/attestations.py:103-134`): one transaction restores every validated record with
//! last-write-wins on `updated_at`, keeps local evidence that diverges from or runs ahead of
//! the backup, rebuilds new tasks' paths, replaces restored tasks' blocking edges and appends
//! the attestation history each stored task lacks.
//!
//! Python's best-effort search reindex after a restore is not ported: the native tasks
//! search index is not this chunk's, and Python only logs its failure.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use super::load::{Loaded, parse_timestamp};
use super::normalize_timestamp;
use crate::write::WriteError;
use crate::write::task_history::stored_record;

/// The restored columns, in `restored_values` order (`sync/tasks.py:610-652`).
const COLUMNS: &str = "project_id, title, description, parent_task_id, priority, task_type, \
     created_at, updated_at, created_in_session_id, claimed_by_session_id, commits, closed_at, \
     closed_reason, hold_state, follow_up_at, closed_in_session_id, closed_commit_sha, labels, \
     review_status, review_feedback, review_fail_count, review_epoch, validation_criteria, \
     validation_override_reason, category, assigned_agent, implementation_domain, \
     additional_skills, start_date, due_date, escalated_at, escalation_reason, seq_num, path_cache";

const META: &str = "id, updated_at, seq_num, path_cache, project_id, parent_task_id, \
     claimed_by_session_id, created_in_session_id, closed_in_session_id, labels";

const SECURITY_REVIEW: &str = "security-review";

/// The restore's view of one stored task (`existing_tasks`).
#[derive(Clone)]
struct Meta {
    updated_at: Option<DateTime<Utc>>,
    seq_num: Option<i32>,
    path_cache: Option<String>,
    project_id: Option<Uuid>,
    parent: Option<Uuid>,
    claimed: Option<Uuid>,
    created: Option<Uuid>,
    closed: Option<Uuid>,
    labels: Option<Value>,
}

fn meta(row: &Row) -> Result<(Uuid, Meta), TransactionError> {
    Ok((
        row.try_get(0)?,
        Meta {
            updated_at: row.try_get(1)?,
            seq_num: row.try_get(2)?,
            path_cache: row.try_get(3)?,
            project_id: row.try_get(4)?,
            parent: row.try_get(5)?,
            claimed: row.try_get(6)?,
            created: row.try_get(7)?,
            closed: row.try_get(8)?,
            labels: row.try_get(9)?,
        },
    ))
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|text| Uuid::parse_str(text).ok())
}

fn timestamp(value: &Value) -> Value {
    parse_timestamp(value).map_or(Value::Null, |time| normalize_timestamp(time).into())
}

/// Restores `records`, which [`super::load::load`] bound to project `owner`, and returns the
/// imported plus updated count.
pub(super) async fn restore(
    pool: &Pool,
    owner: Uuid,
    records: &[Loaded],
) -> Result<u64, WriteError> {
    pool.transaction(None, async |tx| {
        tx.execute("SET CONSTRAINTS ALL DEFERRED", &[]).await?;
        let mut tasks = HashMap::new();
        for row in tx.query(&format!("SELECT {META} FROM tasks"), &[]).await? {
            let (id, meta) = meta(&row)?;
            tasks.insert(id, meta);
        }
        // A restore writes only `owner`'s tasks: before any write, refuse a record whose id
        // or parent names another project's task. Python does not check this.
        let foreign = |id: Uuid| {
            tasks
                .get(&id)
                .is_some_and(|meta| meta.project_id != Some(owner))
        };
        for record in records {
            if Uuid::parse_str(record.id()).is_ok_and(foreign)
                || uuid(&record.data["parent_id"]).is_some_and(foreign)
            {
                return Err(WriteError::Restore(format!(
                    "Task backup record {} names a task outside project {owner}",
                    record.id()
                )));
            }
        }
        let mut occupied: HashMap<Option<Uuid>, HashSet<i32>> = HashMap::new();
        let mut max_seq: HashMap<Option<Uuid>, i32> = HashMap::new();
        for meta in tasks.values() {
            if let Some(seq) = meta.seq_num {
                occupied.entry(meta.project_id).or_default().insert(seq);
                let max = max_seq.entry(meta.project_id).or_default();
                *max = (*max).max(seq);
            }
        }
        let sessions: HashSet<Uuid> = tx
            .query("SELECT id FROM sessions", &[])
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()
            .map_err(TransactionError::from)?;
        let known = |session: Option<Uuid>| session.filter(|id| sessions.contains(id));

        let mut restored = 0;
        let mut parents = HashSet::new();
        let mut pending_deps = Vec::new();
        let mut rebuilds = Vec::new();
        let mut handled = HashSet::new();
        for record in records {
            let Ok(id) = Uuid::parse_str(record.id()) else {
                continue;
            };
            let Some(updated_at) = parse_timestamp(&record.data["updated_at"]) else {
                continue;
            };
            let existing = if let Some(slot) = tasks.get_mut(&id) {
                // Task metadata and its evidence form one restore bundle: never apply a
                // backup's state over conflicting or later local evidence.
                let keep_local = restore_attestations(tx, id, &record.history).await?;
                handled.insert(id);
                let Some(row) = tx
                    .query_opt(&format!("SELECT {META} FROM tasks WHERE id = $1"), &[&id])
                    .await?
                else {
                    return Err(WriteError::Restore(format!("Locked task {id} disappeared")));
                };
                let (_, locked) = meta(&row)?;
                if locked.project_id != Some(owner) {
                    // Moved since the snapshot: refuse, which rolls back the evidence above.
                    return Err(WriteError::Restore(format!(
                        "Task {id} left project {owner} during restore"
                    )));
                }
                *slot = locked.clone();
                if keep_local {
                    continue;
                }
                Some(locked)
            } else {
                None
            };
            if existing
                .as_ref()
                .is_some_and(|meta| meta.updated_at.is_some_and(|db| updated_at <= db))
            {
                continue;
            }
            let mut values = restored_values(record, existing.as_ref(), &known);
            let project = uuid(&values["project_id"]);
            let row_meta = Meta {
                updated_at: Some(updated_at),
                seq_num: None,
                path_cache: None,
                project_id: project,
                parent: uuid(&values["parent_task_id"]),
                claimed: uuid(&values["claimed_by_session_id"]),
                created: uuid(&values["created_in_session_id"]),
                closed: uuid(&values["closed_in_session_id"]),
                labels: existing.as_ref().and_then(|meta| meta.labels.clone()),
            };
            let parent = row_meta.parent;
            if let Some(meta) = existing {
                let changed = tx
                    .execute(
                        &format!(
                            "UPDATE tasks SET ({COLUMNS}) = (SELECT {COLUMNS} FROM \
                             jsonb_populate_record(NULL::tasks, $2::jsonb)) WHERE id = $1 \
                             AND (updated_at IS NULL OR updated_at < $3)"
                        ),
                        &[&id, &values, &updated_at],
                    )
                    .await?;
                if changed == 0 {
                    continue;
                }
                parents.extend(parent);
                let updated = Meta {
                    seq_num: meta.seq_num,
                    path_cache: meta.path_cache,
                    ..row_meta
                };
                tasks.insert(id, updated);
            } else {
                // A new task keeps its backup sequence number when it is free.
                let claimed = occupied.entry(project).or_default();
                let free = record
                    .data
                    .get("seq_num")
                    .and_then(Value::as_i64)
                    .and_then(|seq| i32::try_from(seq).ok())
                    .filter(|seq| !claimed.contains(seq));
                let seq = match free {
                    Some(seq) => seq,
                    None => max_seq
                        .get(&project)
                        .copied()
                        .unwrap_or_default()
                        .checked_add(1)
                        .ok_or_else(|| {
                            WriteError::Restore(format!(
                                "No sequence number is left for restored task {id}"
                            ))
                        })?,
                };
                claimed.insert(seq);
                let max = max_seq.entry(project).or_default();
                *max = (*max).max(seq);
                values["seq_num"] = seq.into();
                values["path_cache"] = seq.to_string().into();
                let inserted = tx
                    .execute(
                        &format!(
                            "INSERT INTO tasks (id, {COLUMNS}) SELECT $1, {COLUMNS} FROM \
                             jsonb_populate_record(NULL::tasks, $2::jsonb) \
                             ON CONFLICT (id) DO NOTHING"
                        ),
                        &[&id, &values],
                    )
                    .await?;
                if inserted == 0 {
                    continue;
                }
                parents.extend(parent);
                // Paths are rebuilt once every task exists, so file order cannot truncate
                // a child's hierarchy.
                rebuilds.push(id);
                let inserted = Meta {
                    seq_num: Some(seq),
                    path_cache: Some(seq.to_string()),
                    ..row_meta
                };
                tasks.insert(id, inserted);
            }
            restored += 1;
            if let Some(deps) = record.data.get("deps_on") {
                let deps: Vec<Uuid> = deps
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(uuid)
                    .collect();
                pending_deps.push((id, deps));
            }
        }

        for id in rebuilds {
            let path = path_cache(&tasks, id);
            tx.execute(
                "UPDATE tasks SET path_cache = $1 WHERE id = $2",
                &[&path, &id],
            )
            .await?;
            if let Some(meta) = tasks.get_mut(&id) {
                meta.path_cache = Some(path);
            }
        }

        for (id, deps) in pending_deps {
            tx.execute(
                "DELETE FROM task_dependencies WHERE task_id = $1 AND dep_type = 'blocks'",
                &[&id],
            )
            .await?;
            for depends_on in deps {
                if !tasks.contains_key(&depends_on) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
                     VALUES ($1, $2, 'blocks', now())
                     ON CONFLICT (task_id, depends_on, dep_type) DO NOTHING",
                    &[&id, &depends_on],
                )
                .await?;
            }
        }

        // Append the evidence history each stored task lacks.
        for record in records {
            if let Ok(id) = Uuid::parse_str(record.id())
                && !handled.contains(&id)
                && tasks.contains_key(&id)
            {
                restore_attestations(tx, id, &record.history).await?;
            }
        }
        verify_parents(tx, owner, &parents).await?;
        Ok(restored)
    })
    .await
}

/// `restored_values` (`sync/tasks.py:536-652`) as a `tasks` row object.
fn restored_values(
    record: &Loaded,
    existing: Option<&Meta>,
    known: &impl Fn(Option<Uuid>) -> Option<Uuid>,
) -> Value {
    let data = &record.data;
    let state = &record.state;
    // A key that is absent or null falls back to the next source (`sync/tasks.py:553-579`).
    let given = |map: &Map<String, Value>, key: &str| {
        map.get(key).filter(|value| !value.is_null()).cloned()
    };
    let session = |value: Option<Value>, stored: Option<Uuid>| {
        known(value.as_ref().map_or(stored, uuid)).map(|id| id.to_string())
    };
    let mut labels = data.get("labels").cloned().unwrap_or(Value::Null);
    if let Some(meta) = existing {
        labels = retain_security_review(meta.labels.as_ref(), labels);
    }
    let truthy = |value: &Value| match value {
        Value::Array(items) => !items.is_empty(),
        value => !value.is_null(),
    };
    let present = |key: &str| data.get(key).cloned().unwrap_or(Value::Null);
    let review = &record.review;
    json!({
        "project_id": present("project_id"),
        "title": data["title"],
        "description": present("description"),
        "parent_task_id": present("parent_id"),
        "priority": data.get("priority").cloned().unwrap_or(json!(2)),
        "task_type": data.get("task_type").cloned().unwrap_or(json!("task")),
        "created_at": timestamp(&data["created_at"]),
        "updated_at": timestamp(&data["updated_at"]),
        "created_in_session_id": session(
            given(data, "created_in_session_id"),
            existing.and_then(|meta| meta.created)),
        "claimed_by_session_id": session(
            given(data, "claimed_by_session_id").or_else(|| given(state, "owner_session_id")),
            existing.and_then(|meta| meta.claimed)),
        "commits": data.get("commits").filter(|commits| truthy(commits)),
        "closed_at": timestamp(record.field_or_state("closed_at")),
        "closed_reason": record.field_or_state("closed_reason"),
        "hold_state": state.get("hold_state"),
        "follow_up_at": timestamp(state.get("follow_up_at").unwrap_or(&Value::Null)),
        "closed_in_session_id": session(
            given(data, "closed_in_session_id").or_else(|| given(state, "closed_in_session_id")),
            existing.and_then(|meta| meta.closed)),
        "closed_commit_sha": record.field_or_state("closed_commit_sha"),
        "labels": if truthy(&labels) { labels } else { Value::Null },
        "review_status": review.status,
        "review_feedback": review.feedback,
        "review_fail_count": review.fail_count,
        "review_epoch": review.epoch,
        "validation_criteria": review.criteria,
        "validation_override_reason": review.override_reason,
        "category": present("category"),
        "assigned_agent": state.get("assigned_agent"),
        "implementation_domain": state.get("implementation_domain"),
        "additional_skills": state.get("additional_skills"),
        "start_date": present("start_date"),
        "due_date": present("due_date"),
        "escalated_at": timestamp(record.field_or_state("escalated_at")),
        "escalation_reason": record.field_or_state("escalation_reason"),
        "seq_num": existing.and_then(|meta| meta.seq_num),
        "path_cache": existing.and_then(|meta| meta.path_cache.clone()),
    })
}

/// `retain_security_review_label` (`storage/tasks/_label_policy.py:27-34`).
fn retain_security_review(previous: Option<&Value>, proposed: Value) -> Value {
    let decoded;
    let previous = match previous {
        Some(Value::String(text)) => {
            decoded = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
            &decoded
        }
        Some(previous) => previous,
        None => &Value::Null,
    };
    let has = |labels: &Value| {
        labels
            .as_array()
            .is_some_and(|labels| labels.iter().any(|label| label == SECURITY_REVIEW))
    };
    if !has(previous) || has(&proposed) {
        return proposed;
    }
    let mut labels = proposed.as_array().cloned().unwrap_or_default();
    labels.push(SECURITY_REVIEW.into());
    Value::Array(labels)
}

/// `_compute_path_cache` (`sync/tasks.py:115-147`) over the restore's task view, which
/// holds every stored task as this transaction sees it.
fn path_cache(tasks: &HashMap<Uuid, Meta>, id: Uuid) -> String {
    let task = &tasks[&id];
    let mut parts: Vec<String> = task.seq_num.iter().map(i32::to_string).collect();
    let mut parent = task.parent;
    for _ in 0..100 {
        let Some(row) = parent
            .and_then(|parent| tasks.get(&parent))
            .filter(|row| row.project_id == task.project_id)
        else {
            break;
        };
        let Some(seq) = row.seq_num else {
            break;
        };
        parts.insert(0, seq.to_string());
        parent = row.parent;
    }
    parts.join(".")
}

/// Holds each parent a restored row names until commit and refuses the restore, which rolls
/// it back, when one is missing or outside `owner`: the foreign key binds the id alone, and
/// the pre-write snapshot cannot see a parent that moved or was inserted since.
async fn verify_parents(
    tx: &Transaction<'_>,
    owner: Uuid,
    parents: &HashSet<Uuid>,
) -> Result<(), WriteError> {
    let parents: Vec<Uuid> = parents.iter().copied().collect();
    let mut held = HashMap::new();
    for row in tx
        .query(
            "SELECT id, project_id FROM tasks WHERE id = ANY($1) FOR SHARE",
            &[&parents],
        )
        .await?
    {
        let id: Uuid = row.try_get(0).map_err(TransactionError::from)?;
        let project: Option<Uuid> = row.try_get(1).map_err(TransactionError::from)?;
        held.insert(id, project);
    }
    for parent in parents {
        match held.get(&parent) {
            Some(Some(project)) if *project == owner => {}
            Some(_) => {
                return Err(WriteError::Restore(format!(
                    "Restored parent task {parent} is outside project {owner}"
                )));
            }
            None => {
                return Err(WriteError::Restore(format!(
                    "Restored parent task {parent} does not exist"
                )));
            }
        }
    }
    Ok(())
}

/// `restore_attestations` (`tasks/attestations.py:103-134`): appends backup history the task
/// lacks. Returns whether the stored history diverges from or runs ahead of the backup.
async fn restore_attestations(
    tx: &Transaction<'_>,
    task_id: Uuid,
    history: &[Value],
) -> Result<bool, WriteError> {
    if tx
        .query_opt(
            "SELECT id FROM tasks WHERE id = $1 FOR NO KEY UPDATE",
            &[&task_id],
        )
        .await?
        .is_none()
    {
        return Err(WriteError::Restore(
            "attestation restore task does not exist".to_owned(),
        ));
    }
    let mut stored = Vec::new();
    for row in tx
        .query(
            "SELECT id::text, task_id::text, author, body FROM task_comments
             WHERE task_id = $1 AND author_type = 'task_attestation'",
            &[&task_id],
        )
        .await?
    {
        stored.push(stored_record(&row).map_err(|error| WriteError::Restore(error.to_string()))?);
    }
    stored.sort_by_key(|record| record["sequence"].as_i64().unwrap_or_default());
    // Value equality ignores object key order and keeps JSON types (`_same_content`).
    if stored
        .iter()
        .zip(history)
        .any(|(stored, backup)| stored != backup)
        || stored.len() > history.len()
    {
        return Ok(true);
    }
    for record in &history[stored.len()..] {
        let body = serde_json::to_string(record)
            .map_err(|error| WriteError::Restore(error.to_string()))?;
        tx.execute(
            "INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
             VALUES ($1::text::uuid, $2, $3, 'task_attestation', $4, $5::text::timestamptz,
                     $5::text::timestamptz)",
            &[
                &record["id"].as_str(),
                &task_id,
                &record["session_id"].as_str(),
                &body,
                &record["created_at"].as_str(),
            ],
        )
        .await?;
    }
    Ok(false)
}

#[cfg(test)]
#[path = "restore/tests.rs"]
mod tests;
