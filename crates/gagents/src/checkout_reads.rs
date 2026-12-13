//! Machine-scoped reads of registered worktrees and clones.

use tokio_postgres::{Client, Error};
use uuid::Uuid;

/// Read the worktree owner. An absent row and an unowned row are distinct.
pub async fn worktree_branch_owner(
    client: &Client,
    project: Uuid,
    machine: Uuid,
    branch: &str,
) -> Result<Option<Option<Uuid>>, Error> {
    let row = client
        .query_opt(
            "SELECT agent_session_id FROM worktrees
             WHERE project_id = $1 AND machine_id = $2 AND branch_name = $3",
            &[&project, &machine, &branch],
        )
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// Read the owner of one eligible clone. Cleanup rows are ignored.
/// An absent row and an unowned row are distinct. Multiple eligible rows are an error.
pub async fn clone_branch_owner(
    client: &Client,
    project: Uuid,
    machine: Uuid,
    branch: &str,
) -> Result<Option<Option<Uuid>>, Error> {
    let row = client
        .query_opt(
            "SELECT agent_session_id FROM clones
             WHERE project_id = $1 AND machine_id = $2 AND branch_name = $3
             AND status <> 'cleanup'",
            &[&project, &machine, &branch],
        )
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}
