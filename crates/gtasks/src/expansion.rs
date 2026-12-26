//! Expansion output: applying a compiled expansion run to the task tree and resetting it
//! (`tasks/expansion/_apply.py`, `_reset.py`).

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::write::WriteError;
pub use crate::write::expansion::{ResetOutput, apply_run};

/// Deletes the tasks one expansion run generated, or none of them.
pub async fn reset_expansion_output(
    pool: &Pool,
    parent_task_id: Uuid,
    run_id: Option<Uuid>,
) -> Result<ResetOutput, WriteError> {
    let (output, _vacated) =
        crate::write::expansion::reset_in(pool, parent_task_id, run_id).await?;
    Ok(output)
}
