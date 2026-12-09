//! Parent-session lineage.

use std::collections::HashSet;

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use uuid::Uuid;

/// Follow a session's parents within the caller's transaction. A session is never
/// its own ancestor, so that case answers before any read. From each unseen node
/// the walk stops at the ancestor (true), a missing row or parent (false), or the
/// first repeated node (false). The walk has no length cap.
pub async fn is_ancestor(
    tx: &Transaction<'_>,
    ancestor_id: Uuid,
    session_id: Uuid,
) -> Result<bool, TransactionError> {
    if ancestor_id == session_id {
        return Ok(false);
    }
    let mut seen = HashSet::from([session_id]);
    let mut current = session_id;
    loop {
        let row = tx
            .query_opt(
                "SELECT parent_session_id FROM sessions WHERE id = $1",
                &[&current],
            )
            .await?;
        let parent = match row {
            Some(row) => row.try_get::<_, Option<Uuid>>(0).map_err(RowError::from)?,
            None => None,
        };
        match parent {
            None => return Ok(false),
            Some(parent) if parent == ancestor_id => return Ok(true),
            Some(parent) if !seen.insert(parent) => return Ok(false),
            Some(parent) => current = parent,
        }
    }
}
