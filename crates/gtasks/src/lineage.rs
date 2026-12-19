//! Parent-session lineage: Python's `SessionManager.is_ancestor`
//! (storage/sessions/_lineage_discovery.py:107). Sessions re-export it, so one walk serves both.

use std::collections::HashSet;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use tokio_postgres::Error;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::refs::QueryRows;

/// Follow a session's parents within the caller's transaction. A session is never
/// its own ancestor, so that case answers before any read. From each unseen node
/// the walk stops at the ancestor (true), a missing row or parent (false), or the
/// first repeated node (false). The walk has no length cap.
pub async fn is_ancestor(
    tx: &Transaction<'_>,
    ancestor_id: Uuid,
    session_id: Uuid,
) -> Result<bool, TransactionError> {
    is_ancestor_with(
        tx,
        |tx, statement, params| Box::pin(tx.query(statement, params)),
        ancestor_id,
        session_id,
    )
    .await
}

/// [`is_ancestor`] on any connection, through its `query`.
pub(crate) async fn is_ancestor_with<C, E: From<Error>>(
    connection: &C,
    query: impl for<'a> Fn(&'a C, &'a str, &'a [&'a (dyn ToSql + Sync)]) -> QueryRows<'a, E>,
    ancestor_id: Uuid,
    session_id: Uuid,
) -> Result<bool, E> {
    if ancestor_id == session_id {
        return Ok(false);
    }
    let mut seen = HashSet::from([session_id]);
    let mut current = session_id;
    loop {
        let rows = query(
            connection,
            "SELECT parent_session_id FROM sessions WHERE id = $1",
            &[&current],
        )
        .await?;
        let parent = match rows.first() {
            Some(row) => row.try_get::<_, Option<Uuid>>(0)?,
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
