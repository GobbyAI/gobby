//! Task create under the per-project sequence lock
//! (src/gobby/storage/tasks/_creation.py:28-67,110-274).

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction};

use super::{WriteError, column};
use crate::mcp::{TASK_TYPE_ALIASES, TASK_TYPES};

/// `MAX_TASK_HIERARCHY_DEPTH` for the path walk (`_creation.py:233`).
const MAX_DEPTH: usize = 100;

/// `VALID_CATEGORIES` (src/gobby/storage/tasks/_models.py:44-55).
const CATEGORIES: [&str; 8] = [
    "code", "config", "docs", "manual", "planning", "refactor", "research", "test",
];

/// `IMPLEMENTATION_DOMAINS` (src/gobby/tasks/categories.py:10).
const DOMAINS: [&str; 3] = ["backend", "frontend", "fullstack"];

/// `TaskSeqAllocation` (src/gobby/storage/hub/protocol.py:130-134,
/// src/gobby/storage/hub/postgres_pool.py:911-912).
struct TaskSeqAllocation<'a>(&'a str);

impl LockTarget for TaskSeqAllocation<'_> {
    fn priority(&self) -> i32 {
        200
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("task_seq:{}", self.0)]
    }
}

/// The fields a create writes. Validation and normalization happen in
/// [`create_task`], as Python's `_create_task_in_transaction` does them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub project_id: String,
    pub title: String,
    pub description: Option<String>,
    pub parent_task_id: Option<String>,
    pub priority: i64,
    pub task_type: String,
    pub labels: Option<Vec<String>>,
    pub category: Option<String>,
    pub validation_criteria: Option<String>,
    pub implementation_domain: Option<String>,
}

/// Insert one task and return its id. The sequence number is the project's
/// highest plus one under the project's sequence lock; a parent is held FOR UPDATE
/// and refused when closed.
pub async fn create_task(pool: &Pool, task: &NewTask) -> Result<String, WriteError> {
    let task_type = validate_task_type(&task.task_type)?;
    let category = task
        .category
        .as_deref()
        .map(validate_category)
        .transpose()?;
    let domain = task
        .implementation_domain
        .as_deref()
        .map(validate_domain)
        .transpose()?;
    // Python stores `json.dumps(labels) if labels else None`: an empty list is NULL.
    let labels = task
        .labels
        .as_ref()
        .filter(|labels| !labels.is_empty())
        .map(|labels| serde_json::json!(labels));
    let lock = TaskSeqAllocation(&task.project_id);
    pool.transaction(Some(&lock), async |tx| {
        if let Some(parent) = &task.parent_task_id {
            lock_open_parent(tx, parent).await?;
        }
        let row = tx
            .query_one(
                "INSERT INTO tasks (
                     id, project_id, title, description, parent_task_id,
                     priority, task_type, labels, review_status, category,
                     validation_criteria, review_fail_count, implementation_domain, seq_num
                 )
                 SELECT gen_random_uuid(), $1::text::uuid, $2, $3, $4::text::uuid,
                        $5::bigint, $6, $7, 'pending', $8, $9, 0, $10,
                        COALESCE(MAX(seq_num), 0) + 1
                 FROM tasks WHERE project_id = $1::text::uuid
                 RETURNING id::text, seq_num",
                &[
                    &task.project_id,
                    &task.title,
                    &task.description,
                    &task.parent_task_id,
                    &task.priority,
                    &task_type,
                    &labels,
                    &category,
                    &task.validation_criteria,
                    &domain,
                ],
            )
            .await?;
        let id: String = column(&row, 0)?;
        let seq: i32 = column(&row, 1)?;
        let path = path_cache(tx, seq, task.parent_task_id.clone()).await?;
        tx.execute(
            "UPDATE tasks SET path_cache = $1 WHERE id = $2::text::uuid",
            &[&path, &id],
        )
        .await?;
        Ok(id)
    })
    .await
}

/// `_lock_open_parent` (`_creation.py:110-131`). A missing parent is left to the
/// foreign key at INSERT.
async fn lock_open_parent(tx: &Transaction<'_>, parent: &str) -> Result<(), WriteError> {
    let Some(row) = tx
        .query_opt(
            "SELECT seq_num, closed_at IS NOT NULL FROM tasks
             WHERE id = $1::text::uuid FOR UPDATE",
            &[&parent],
        )
        .await?
    else {
        return Ok(());
    };
    if column(&row, 1)? {
        let parent_ref = column::<Option<i32>>(&row, 0)?
            .filter(|seq| *seq != 0)
            .map_or_else(|| parent.to_owned(), |seq| format!("#{seq}"));
        return Err(WriteError::ParentClosed {
            parent_task_id: parent.to_owned(),
            parent_ref,
        });
    }
    Ok(())
}

/// The dotted seq path from the root down to the new task (`_creation.py:230-247`).
async fn path_cache(
    tx: &Transaction<'_>,
    seq: i32,
    mut parent: Option<String>,
) -> Result<String, WriteError> {
    let mut parts = vec![seq.to_string()];
    while let Some(id) = parent.take() {
        if parts.len() > MAX_DEPTH {
            break;
        }
        let Some(row) = tx
            .query_opt(
                "SELECT seq_num, parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
        else {
            break;
        };
        let Some(seq) = column::<Option<i32>>(&row, 0)? else {
            break;
        };
        parts.push(seq.to_string());
        parent = column(&row, 1)?;
    }
    parts.reverse();
    Ok(parts.join("."))
}

/// `validate_task_type` (src/gobby/tasks/task_types.py:30-41).
pub(crate) fn validate_task_type(task_type: &str) -> Result<String, WriteError> {
    let raw = task_type.trim().to_lowercase();
    let named = TASK_TYPE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == raw)
        .map_or(raw.as_str(), |(_, canonical)| canonical);
    TASK_TYPES
        .into_iter()
        .find(|known| *known == named)
        .map(str::to_owned)
        .ok_or_else(|| {
            WriteError::Invalid(format!(
                "Invalid task_type '{task_type}'. Expected one of: {}.",
                TASK_TYPES.join(", ")
            ))
        })
}

/// `validate_category` (src/gobby/storage/tasks/_models.py:90-110).
pub(crate) fn validate_category(category: &str) -> Result<String, WriteError> {
    one_of(category, "category", &CATEGORIES)
}

/// `validate_implementation_domain` (src/gobby/storage/tasks/_models.py:113-123).
pub(crate) fn validate_domain(domain: &str) -> Result<String, WriteError> {
    one_of(domain, "implementation_domain", &DOMAINS)
}

/// Lowercase and strip `value`, then require it in `allowed` (sorted, as Python
/// prints `sorted(...)`).
fn one_of(value: &str, field: &str, allowed: &[&str]) -> Result<String, WriteError> {
    let normalized = value.trim().to_lowercase();
    if allowed.contains(&normalized.as_str()) {
        return Ok(normalized);
    }
    Err(WriteError::Invalid(format!(
        "Invalid {field} '{value}'. Expected one of: {}.",
        allowed.join(", ")
    )))
}
