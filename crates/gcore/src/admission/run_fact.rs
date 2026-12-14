//! The verified run fact of a pipeline step: read from the hub, never accepted from a caller.
//!
//! A pipeline step's tool call can carry provenance of the run and step that issued it. That
//! provenance exists only as a [`VerifiedRunFact`] built here, from the step and execution rows
//! the hub holds in one read-only snapshot. No row type and no fact constructor leaves this
//! crate, so a family can carry a fact but never make one:
//!
//! ```compile_fail
//! let _ = gobby_core::admission::RunSnapshot::default();
//! ```
//!
//! ```compile_fail
//! let _ = gobby_core::admission::ExecutionRow { id: String::new() };
//! ```

use std::collections::HashSet;

use tokio_postgres::IsolationLevel;
use uuid::Uuid;

use crate::mcp::VerifiedRunFact;
use crate::postgres_pool::Pool;

/// The most executions a verified lineage holds, the invoking run and its ancestors
/// together. A longer lineage verifies nothing.
pub const RUN_LINEAGE_DEPTH_LIMIT: usize = 32;

/// Why the hub could not be read. A consumer refuses on it exactly as it refuses on no fact,
/// and shows neither its text nor any id.
#[derive(Debug, thiserror::Error)]
pub enum RunFactError {
    /// No pooled connection was available.
    #[error("the run lineage read could not reach the hub")]
    Pool,
    /// The snapshot read failed.
    #[error("the run lineage read failed")]
    Read,
}

/// The verified fact for step row `step_row_id` of execution `run_id`, read in one read-only
/// snapshot. It exists only when the step row belongs to that execution and is running, and
/// the execution's whole lineage, up to its null-parent root, is acyclic, within
/// [`RUN_LINEAGE_DEPTH_LIMIT`] and in `project_id`. Any other state, a malformed id included,
/// is `Ok(None)`. `project_id` must come from the verified dispatch authority, never from a
/// tool argument or a request body.
pub async fn verify_run_fact(
    db: &Pool,
    run_id: &str,
    step_row_id: i64,
    project_id: &str,
) -> Result<Option<VerifiedRunFact>, RunFactError> {
    // Malformed ids verify nothing, and never reach SQL.
    let (Ok(run), Ok(project)) = (Uuid::parse_str(run_id), Uuid::parse_str(project_id)) else {
        return Ok(None);
    };
    let mut client = db.get().await.map_err(|_| RunFactError::Pool)?;
    // Transaction-scoped isolation only: nothing is left on the pooled connection.
    let snapshot = client
        .build_transaction()
        .read_only(true)
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(|_| RunFactError::Read)?;
    // The pipeline executor marks a step running before it executes it.
    let Some(step) = snapshot
        .query_opt(
            "SELECT step_id FROM step_executions
             WHERE id = $1::int8 AND execution_id = $2 AND status = 'running'",
            &[&step_row_id, &run],
        )
        .await
        .map_err(|_| RunFactError::Read)?
    else {
        return Ok(None);
    };
    let step_id: String = step.get(0);
    let mut lineage = Vec::with_capacity(RUN_LINEAGE_DEPTH_LIMIT);
    let mut seen = HashSet::with_capacity(RUN_LINEAGE_DEPTH_LIMIT);
    let mut current = run;
    let root = loop {
        if lineage.len() == RUN_LINEAGE_DEPTH_LIMIT || !seen.insert(current) {
            return Ok(None);
        }
        let Some(row) = snapshot
            .query_opt(
                "SELECT parent_execution_id, project_id FROM pipeline_executions WHERE id = $1",
                &[&current],
            )
            .await
            .map_err(|_| RunFactError::Read)?
        else {
            return Ok(None);
        };
        let (parent, row_project): (Option<Uuid>, Uuid) = (row.get(0), row.get(1));
        if row_project != project {
            return Ok(None);
        }
        lineage.push(current);
        match parent {
            None => break current,
            Some(parent) => current = parent,
        }
    };
    snapshot.commit().await.map_err(|_| RunFactError::Read)?;
    Ok(Some(VerifiedRunFact::new(
        run.to_string(),
        lineage.get(1).map(Uuid::to_string),
        root.to_string(),
        project.to_string(),
        step_row_id,
        step_id,
    )))
}
