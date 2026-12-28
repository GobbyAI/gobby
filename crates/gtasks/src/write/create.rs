//! Task create under the per-project sequence lock
//! (src/gobby/storage/tasks/_creation.py:28-67,110-274).

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use uuid::Uuid;

use super::annotations::set_source_files_in;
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
pub(crate) struct TaskSeqAllocation<'a>(pub(crate) &'a str);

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

/// What the MCP tool writes beyond [`NewTask`] (`_crud.py:196-246`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extras {
    pub created_in_session_id: Option<String>,
    /// The owner the task is inserted with; its claim is recorded in the same transaction.
    pub claimed_by_session_id: Option<String>,
    /// Stored as given: an empty list stays a list, unlike labels.
    pub additional_skills: Option<Vec<String>>,
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub assigned_agent: Option<String>,
}

/// A new task's validated enum fields.
pub(crate) struct Checked {
    task_type: String,
    category: Option<String>,
    domain: Option<String>,
}

/// A written task, not yet committed.
pub(crate) struct Created {
    pub id: String,
    pub seq: i32,
}

/// Insert one task and return its id. The sequence number is the project's
/// highest plus one under the project's sequence lock; a parent is held FOR UPDATE
/// and refused when closed.
pub async fn create_task(pool: &Pool, task: &NewTask) -> Result<String, WriteError> {
    let checked = checked(task)?;
    let lock = TaskSeqAllocation(&task.project_id);
    pool.transaction(Some(&lock), async |tx| {
        Ok(create_in(tx, task, &checked, &Extras::default()).await?.id)
    })
    .await
}

/// Validate the enum fields in `_creation.py`'s order: task type, category, domain.
pub(crate) fn checked(task: &NewTask) -> Result<Checked, WriteError> {
    Ok(Checked {
        task_type: validate_task_type(&task.task_type)?,
        category: task
            .category
            .as_deref()
            .map(validate_category)
            .transpose()?,
        domain: task
            .implementation_domain
            .as_deref()
            .map(validate_domain)
            .transpose()?,
    })
}

/// [`create_task`] inside `tx`, which holds the project's [`TaskSeqAllocation`]. The parent row
/// stays locked until `tx` ends, so a close cannot pass between its open check and the commit.
pub(crate) async fn create_in(
    tx: &Transaction<'_>,
    task: &NewTask,
    checked: &Checked,
    extras: &Extras,
) -> Result<Created, WriteError> {
    // Python stores `json.dumps(labels) if labels else None`: an empty list is NULL.
    let labels = task
        .labels
        .as_ref()
        .filter(|labels| !labels.is_empty())
        .map(|labels| serde_json::json!(labels));
    let skills = extras
        .additional_skills
        .as_ref()
        .map(|skills| serde_json::json!(skills));
    if let Some(parent) = &task.parent_task_id {
        lock_open_parent(tx, parent).await?;
    }
    let row = tx
        .query_one(
            "INSERT INTO tasks (
                 id, project_id, title, description, parent_task_id,
                 priority, task_type, labels, review_status, category,
                 validation_criteria, review_fail_count, implementation_domain,
                 created_in_session_id, additional_skills, start_date, due_date,
                 claimed_by_session_id, assigned_agent, seq_num
             )
             SELECT gen_random_uuid(), $1::text::uuid, $2, $3, $4::text::uuid,
                    $5::bigint, $6, $7, 'pending', $8, $9, 0, $10,
                    $11::text::uuid, $12::jsonb, $13::text::date, $14::text::date,
                    $15::text::uuid, $16,
                    COALESCE(MAX(seq_num), 0) + 1
             FROM tasks WHERE project_id = $1::text::uuid
             RETURNING id::text, seq_num",
            &[
                &task.project_id,
                &task.title,
                &task.description,
                &task.parent_task_id,
                &task.priority,
                &checked.task_type,
                &labels,
                &checked.category,
                &task.validation_criteria,
                &checked.domain,
                &extras.created_in_session_id,
                &skills,
                &extras.start_date,
                &extras.due_date,
                &extras.claimed_by_session_id,
                &extras.assigned_agent,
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
    Ok(Created { id, seq })
}

/// Replaces the fields an expansion gives a leaf; a field without a value becomes NULL. The caller
/// holds the row lock.
pub(super) async fn rewrite_in(
    tx: &Transaction<'_>,
    task_id: &str,
    task: &NewTask,
    checked: &Checked,
    extras: &Extras,
) -> Result<(), WriteError> {
    let labels = task
        .labels
        .as_ref()
        .filter(|labels| !labels.is_empty())
        .map(|labels| serde_json::json!(labels));
    let skills = extras
        .additional_skills
        .as_ref()
        .map(|skills| serde_json::json!(skills));
    tx.execute(
        "UPDATE tasks SET title = $2, description = $3, priority = $4::bigint, task_type = $5,
                labels = $6, category = $7, validation_criteria = $8,
                implementation_domain = $9, additional_skills = $10::jsonb,
                assigned_agent = $11, updated_at = now()
         WHERE id = $1::text::uuid",
        &[
            &task_id,
            &task.title,
            &task.description,
            &task.priority,
            &checked.task_type,
            &labels,
            &checked.category,
            &task.validation_criteria,
            &checked.domain,
            &skills,
            &extras.assigned_agent,
        ],
    )
    .await?;
    Ok(())
}

/// The files a create declares, stored as `hypothesis` (`_crud.py:231-234`). No other
/// transaction sees the new task yet, so its lifecycle lock is not needed.
pub(crate) async fn declare_files(
    tx: &Transaction<'_>,
    task_id: &str,
    files: &[String],
) -> Result<(), WriteError> {
    set_source_files_in(tx, task_id, files, "hypothesis").await?;
    Ok(())
}

/// Link the creating session (`_crud.py:247-255`), which Python treats as best effort: a failed
/// link is logged and rolled back to its savepoint, and the create goes on.
pub(crate) async fn link_creator(
    tx: &mut Transaction<'_>,
    task_id: &str,
    session_id: &str,
) -> Result<(), TransactionError> {
    let linked = tx
        .with_savepoint(async |link| {
            link.execute(
                "INSERT INTO session_tasks (session_id, task_id, action)
                 VALUES ($1::text::uuid, $2::text::uuid, 'created')
                 ON CONFLICT (session_id, task_id, action) DO NOTHING",
                &[&session_id, &task_id],
            )
            .await
        })
        .await?;
    if let Err(error) = linked {
        tracing::warn!(
            target: "gobby.tasks", %task_id, %session_id, %error,
            "could not link the creating session"
        );
    }
    Ok(())
}

/// Hold `tasks` until `tx` ends, each before any ancestor of it, as a reopen and a close lock
/// them, and otherwise by id. The depth follows the parent links, because [`path_cache`] stops at
/// a task without a sequence number. A task moved between the read and the lock may keep its
/// older place. Returns the tasks that exist, in that order.
pub(crate) async fn lock_existing(
    tx: &Transaction<'_>,
    tasks: &[String],
) -> Result<Vec<Uuid>, WriteError> {
    Ok(task_rows_by_depth(tx, tasks, None, TaskRowLock::Update)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

pub(crate) enum TaskRowLock {
    Read,
    Update,
    NoKeyUpdate,
}

pub(crate) async fn task_rows_by_depth(
    tx: &Transaction<'_>,
    tasks: &[String],
    project: Option<&str>,
    lock: TaskRowLock,
) -> Result<Vec<(Uuid, i32)>, TransactionError> {
    let clause = match lock {
        TaskRowLock::Read => "",
        TaskRowLock::Update => "FOR UPDATE OF t",
        TaskRowLock::NoKeyUpdate => "FOR NO KEY UPDATE OF t",
    };
    let rows = tx
        .query(
            &format!(
                "SELECT t.id, (
             WITH RECURSIVE up(parent, depth) AS (
                 SELECT t.parent_task_id, 0
                 UNION ALL
                 SELECT p.parent_task_id, up.depth + 1
                 FROM up JOIN tasks p ON p.id = up.parent WHERE up.depth < $2
             )
             SELECT MAX(depth) FROM up
         ) AS depth FROM tasks t WHERE t.id = ANY($1::text[]::uuid[])
         AND ($3::text IS NULL OR t.project_id = $3::text::uuid)
         ORDER BY depth DESC, t.id
         {clause}"
            ),
            &[&tasks, &(MAX_DEPTH as i32), &project],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let id = row
                .try_get(0)
                .map_err(gobby_core::postgres_pool::RowError::from)?;
            let depth = row
                .try_get(1)
                .map_err(gobby_core::postgres_pool::RowError::from)?;
            Ok((id, depth))
        })
        .collect()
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
