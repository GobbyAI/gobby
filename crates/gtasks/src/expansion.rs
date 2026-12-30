//! Expansion output: applying a compiled expansion run to the task tree and resetting it
//! (`tasks/expansion/_apply.py`, `_reset.py`).

use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::close::close_vacated_parent;
use crate::closure::ClosureEvaluator;
pub use crate::write::expansion::{ResetOutput, apply_run};
use crate::write::{WriteError, column};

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

/// Deletes the output of `parent`'s latest run that still has any, inside `tx`, which must hold
/// no task row yet. Returns the parents left without children, for [`close_vacated`] once the
/// transaction has committed. `parent` and the tasks below it are left out: closing one of them
/// could close `parent`, which is about to be expanded again.
pub async fn reset_output_in(
    tx: &Transaction<'_>,
    project: Uuid,
    parent: Uuid,
) -> Result<Vec<String>, WriteError> {
    let (_output, vacated) =
        crate::write::expansion::reset_tx(tx, &project.to_string(), parent, None).await?;
    // UNION also ends on a parent cycle.
    let rows = tx
        .query(
            "WITH RECURSIVE below(id) AS (
                 SELECT $2::uuid
                 UNION
                 SELECT t.id FROM tasks t JOIN below ON t.parent_task_id = below.id
             )
             SELECT v FROM unnest($1::text[]) v
             WHERE NOT EXISTS (SELECT 1 FROM below WHERE below.id::text = v)",
            &[&vacated, &parent],
        )
        .await?;
    rows.iter().map(|row| column(row, 0)).collect()
}

/// Closes the parents a committed reset left without children. The reset stands either way, so
/// a parent that cannot be closed is logged and stays open.
pub async fn close_vacated(pool: &Pool, vacated: &[String], evaluator: &dyn ClosureEvaluator) {
    for parent in vacated {
        if let Err(error) = close_vacated_parent(pool, parent, evaluator).await {
            tracing::warn!(task_id = %parent, ?error, "A vacated parent stays open");
        }
    }
}
