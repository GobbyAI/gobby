//! Expansion output: applying a compiled expansion run to the task tree and resetting it
//! (`tasks/expansion/_apply.py`, `_reset.py`).

use gobby_core::postgres_pool::Pool;
use gobby_plans::expansion_runs::ExpansionRun;
use uuid::Uuid;

use crate::write::WriteError;

/// What a reset removed (`ResetExpansionOutputResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetOutput {
    pub parent_task_id: Uuid,
    pub run_id: Option<Uuid>,
    pub deleted_task_ids: Vec<Uuid>,
}

/// Applies the compiled spec of `run_id` to the task tree in one fenced transaction.
pub async fn apply_run(
    _pool: &Pool,
    _run_id: Uuid,
    _session_id: Option<Uuid>,
) -> Result<ExpansionRun, WriteError> {
    Err(WriteError::Invalid(
        "native expansion apply is missing".to_owned(),
    ))
}

/// Deletes the tasks one expansion run generated, or none of them.
pub async fn reset_expansion_output(
    _pool: &Pool,
    _parent_task_id: Uuid,
    _run_id: Option<Uuid>,
) -> Result<ResetOutput, WriteError> {
    Err(WriteError::Invalid(
        "native expansion reset is missing".to_owned(),
    ))
}
