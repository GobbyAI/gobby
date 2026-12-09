//! Operator task reports: doctor, stats and validation history
//! (`cli/tasks/main.py:193-233`, `utils/validation.py:73-79`,
//! `mcp_proxy/tools/tasks/_crud_listing.py:251-331`, `_crud_detail.py:61-102`).

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::WriteError;

/// The global integrity report (`TaskValidator.validate_all`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DoctorReport {
    /// `{id, task_id, depends_on, dep_type}` for each dependency whose task is gone.
    pub orphan_dependencies: Vec<Value>,
    /// `{id, title, project_id}` for each task whose project is gone.
    pub invalid_projects: Vec<Value>,
    /// Each dependency cycle as its task ids.
    pub cycles: Vec<Vec<String>>,
}

impl DoctorReport {
    /// No check found a problem; otherwise the doctor exits as failed.
    pub fn is_clean(&self) -> bool {
        self.orphan_dependencies.is_empty()
            && self.invalid_projects.is_empty()
            && self.cycles.is_empty()
    }
}

/// Runs the three integrity checks across every project.
pub async fn doctor(pool: &Pool) -> Result<DoctorReport, WriteError> {
    let _ = pool;
    Err(WriteError::NotImplemented("doctor"))
}

/// The project's task counts: total, by_state, by_priority, by_type, claimed, unclaimed,
/// closed, escalated, ready and blocked.
pub async fn task_stats(pool: &Pool, project_id: Uuid) -> Result<Value, WriteError> {
    let _ = (pool, project_id);
    Err(WriteError::NotImplemented("task stats"))
}

/// `{task_id, iterations}` for a resolved task, ordered by iteration then id. A task with
/// no history has no iterations. A reference that resolves to no task is a not-found error;
/// the Python oracle returns silently there (`_crud_detail.py:61-102`), a declared
/// lane-local divergence.
pub async fn validation_history(pool: &Pool, task_id: &str) -> Result<Value, WriteError> {
    let _ = (pool, task_id);
    Err(WriteError::NotImplemented("validation history"))
}
