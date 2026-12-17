use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::STATEMENT_LIMIT;
use super::model::Error;

/// Looks up the local default for an already verified project or for the node.
/// A missing project default returns `None` even when node scratch exists.
pub(super) async fn existing_default(
    pool: &Pool,
    local_machine: Uuid,
    verified_project: Option<Uuid>,
) -> Result<Option<Uuid>, Error> {
    pool.transaction_with_local(Some(STATEMENT_LIMIT), None, async |tx| {
        let row = match verified_project {
            Some(project) => {
                tx.query_opt(
                    "SELECT id FROM workspaces
                     WHERE machine_id = $1 AND default_project_id = $2",
                    &[&local_machine, &project],
                )
                .await?
            }
            None => {
                tx.query_opt(
                    "SELECT id FROM workspaces
                     WHERE machine_id = $1 AND name = 'default' AND default_project_id IS NULL",
                    &[&local_machine],
                )
                .await?
            }
        };
        Ok(row.map(|row| row.get(0)))
    })
    .await
}
