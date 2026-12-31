//! Select the active child runs for the helper cancellation tool.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::messaging::admission::DefinitionSource;
use crate::runs::RunReadError;
use crate::termination_authority::{caller_may_terminate_in, helpers_not_owned_refusal};
use crate::termination_requests::Checked;

/// Resolve the authorized parent boundary and collect matching runs in Python's list order.
///
/// An individual run still needs the ordinary stop service's locked recheck before signalling.
///
/// # Errors
///
/// Returns a storage or definition-source error when the boundary cannot be established.
pub async fn check_helpers(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    parent: Uuid,
    name: &str,
) -> Checked<Vec<Uuid>> {
    pool.read_snapshot(async |tx| {
        if !caller_may_terminate_in(tx, definitions, caller, parent, None).await? {
            return Ok(Err(helpers_not_owned_refusal(&parent.to_string())));
        }
        // Python's list_by_parent limits the active set before filtering by helper name.
        let rows = tx
            .query(
                "SELECT id FROM (
                     SELECT id, agent_name, started_at FROM agent_runs
                     WHERE parent_session_id = $1 AND status IN ('running', 'pending')
                     ORDER BY started_at ASC LIMIT 100
                 ) AS children
                 WHERE agent_name = $2 ORDER BY started_at ASC",
                &[&parent, &name],
            )
            .await
            .map_err(RunReadError::from)?;
        Ok(Ok(rows.iter().map(|row| row.get(0)).collect()))
    })
    .await
}
