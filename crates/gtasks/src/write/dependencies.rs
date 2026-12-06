//! The task dependency graph writes (src/gobby/storage/task_dependencies.py:55-155).

use gobby_core::postgres_pool::{LockTarget, Pool};

use super::WriteError;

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
    _pool: &Pool,
    _task_id: &str,
    _depends_on: &str,
    _dep_type: DependencyType,
) -> Result<Dependency, WriteError> {
    Err(WriteError::NotImplemented("add_dependency"))
}

/// Remove one edge. Returns whether a row was removed; a removal bumps the
/// dependent's `updated_at`.
pub async fn remove_dependency(
    _pool: &Pool,
    _task_id: &str,
    _depends_on: &str,
    _dep_type: DependencyType,
) -> Result<bool, WriteError> {
    Err(WriteError::NotImplemented("remove_dependency"))
}
