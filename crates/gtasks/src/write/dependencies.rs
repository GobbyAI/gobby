//! The task dependency graph writes (src/gobby/storage/task_dependencies.py:55-155).

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction};

use super::{WriteError, column, isoformat};

/// The three stored edge kinds (src/gobby/storage/task_dependencies.py:12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyType {
    Blocks,
    Related,
    DiscoveredFrom,
}

impl DependencyType {
    /// The `task_dependencies.dep_type` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocks => "blocks",
            Self::Related => "related",
            Self::DiscoveredFrom => "discovered-from",
        }
    }
}

/// One stored edge, as `TaskDependency` (src/gobby/storage/task_dependencies.py:15-42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub id: i64,
    pub task_id: String,
    pub depends_on: String,
    pub dep_type: DependencyType,
    pub created_at: String,
}

/// Python's `TaskDependencyMutation`: serializes `blocks` cycle checks and inserts
/// (src/gobby/storage/hub/protocol.py:146-153, key at postgres_pool.py:915-916).
pub struct TaskDependencyMutation;

impl LockTarget for TaskDependencyMutation {
    fn priority(&self) -> i32 {
        275
    }

    fn keys(&self) -> Vec<String> {
        vec!["task_dependency_mutation".to_owned()]
    }
}
/// Add `task_id -> depends_on`. A `blocks` edge takes the graph lock and refuses
/// a cycle; a repeated edge keeps its identity; success bumps the dependent's
/// `updated_at`.
pub async fn add_dependency(
    pool: &Pool,
    task_id: &str,
    depends_on: &str,
    dep_type: DependencyType,
) -> Result<Dependency, WriteError> {
    refuse_self(task_id, depends_on)?;
    let lock = (dep_type == DependencyType::Blocks).then_some(&TaskDependencyMutation);
    pool.transaction(lock.map(|lock| lock as &dyn LockTarget), async |tx| {
        add_in(tx, task_id, depends_on, dep_type).await
    })
    .await
}

/// src/gobby/storage/task_dependencies.py:59-60
fn refuse_self(task_id: &str, depends_on: &str) -> Result<(), WriteError> {
    if task_id == depends_on {
        return Err(WriteError::SelfDependency);
    }
    Ok(())
}

/// [`add_dependency`] inside `tx`, which holds [`TaskDependencyMutation`] for a `blocks` edge.
/// A self edge or a cycle is refused before anything is written, so `tx` stays usable.
pub(crate) async fn add_in(
    tx: &Transaction<'_>,
    task_id: &str,
    depends_on: &str,
    dep_type: DependencyType,
) -> Result<Dependency, WriteError> {
    refuse_self(task_id, depends_on)?;
    if dep_type == DependencyType::Blocks && would_create_cycle(tx, task_id, depends_on).await? {
        return Err(WriteError::Cycle {
            task_id: task_id.to_owned(),
            depends_on: depends_on.to_owned(),
        });
    }
    let row = tx
        .query_one(
            "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
             VALUES ($1::text::uuid, $2::text::uuid, $3)
             ON CONFLICT (task_id, depends_on, dep_type)
             DO UPDATE SET dep_type = excluded.dep_type
             RETURNING id::bigint, created_at",
            &[&task_id, &depends_on, &dep_type.as_str()],
        )
        .await?;
    touch(tx, task_id).await?;
    Ok(Dependency {
        id: column(&row, 0)?,
        task_id: task_id.to_owned(),
        depends_on: depends_on.to_owned(),
        dep_type,
        created_at: isoformat(column(&row, 1)?),
    })
}

/// Remove one edge. Returns whether a row was removed; a removal bumps the
/// dependent's `updated_at`.
pub async fn remove_dependency(
    pool: &Pool,
    task_id: &str,
    depends_on: &str,
    dep_type: DependencyType,
) -> Result<bool, WriteError> {
    // src/gobby/storage/task_dependencies.py:92-105
    pool.transaction(None, async |tx| {
        let removed = tx
            .execute(
                "DELETE FROM task_dependencies
                 WHERE task_id = $1::text::uuid AND depends_on = $2::text::uuid AND dep_type = $3",
                &[&task_id, &depends_on, &dep_type.as_str()],
            )
            .await?
            > 0;
        if removed {
            touch(tx, task_id).await?;
        }
        Ok(removed)
    })
    .await
}

/// Whether `depends_on` already reaches `task_id` over `blocks` edges, so the new
/// edge would close a cycle (the walk at task_dependencies.py:131-155).
async fn would_create_cycle(
    tx: &Transaction<'_>,
    task_id: &str,
    depends_on: &str,
) -> Result<bool, WriteError> {
    let row = tx
        .query_one(
            "WITH RECURSIVE reach(id) AS (
                 SELECT $1::text::uuid
                 UNION
                 SELECT d.depends_on FROM task_dependencies d
                 JOIN reach r ON d.task_id = r.id
                 WHERE d.dep_type = 'blocks'
             )
             SELECT EXISTS (SELECT 1 FROM reach WHERE id = $2::text::uuid)",
            &[&depends_on, &task_id],
        )
        .await?;
    column(&row, 0)
}

/// The dependent's timestamp bump on every successful edge write.
async fn touch(tx: &Transaction<'_>, task_id: &str) -> Result<(), WriteError> {
    tx.execute(
        "UPDATE tasks SET updated_at = now() WHERE id = $1::text::uuid",
        &[&task_id],
    )
    .await?;
    Ok(())
}
