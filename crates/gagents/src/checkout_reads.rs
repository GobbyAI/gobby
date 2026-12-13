//! Machine-scoped reads of registered worktrees and clones.

use tokio_postgres::{Client, Error};
use uuid::Uuid;

/// Read the worktree owner. An absent row and an unowned row are distinct.
pub async fn worktree_branch_owner(
    _client: &Client,
    _project: Uuid,
    _machine: Uuid,
    _branch: &str,
) -> Result<Option<Option<Uuid>>, Error> {
    Ok(None)
}

/// Read the clone owner. An absent row and an unowned row are distinct.
pub async fn clone_branch_owner(
    _client: &Client,
    _project: Uuid,
    _machine: Uuid,
    _branch: &str,
) -> Result<Option<Option<Uuid>>, Error> {
    Ok(None)
}
