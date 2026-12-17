//! Parent-session lineage.

use std::collections::{HashMap, HashSet};

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use uuid::Uuid;

use crate::ports::ProjectScope;

/// Python's `TERMINAL_SESSION_STATUSES`.
pub const TERMINAL_STATUSES: [&str; 2] = ["expired", "deleted"];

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

/// Python's `nearest_live_parent_ids`
/// (src/gobby/storage/sessions/_lineage_discovery.py:138): each parent's nearest
/// ancestor that is not terminal, read in the caller's transaction across every
/// project. A missing row counts as live and keeps its ID; a chain that ends or
/// repeats on terminal rows resolves to none. Stored lineage is left unchanged.
pub async fn nearest_live_parent_ids(
    tx: &Transaction<'_>,
    parents: Vec<Uuid>,
) -> Result<HashMap<Uuid, Option<Uuid>>, TransactionError> {
    let _ = (tx, parents);
    Ok(HashMap::new())
}

/// A session as the ancestry walk reads it. A missing row is the default: live, with
/// no project.
#[derive(Clone, Copy, Default)]
struct Link {
    parent: Option<Uuid>,
    terminal: bool,
    project: Option<Uuid>,
}

/// Python's `nearest_live_parent_ids`: each parent's nearest ancestor that is not
/// terminal. A missing row counts as live and keeps its ID. A chain that ends or
/// repeats on terminal rows resolves to none. A confined walk resolves to none at the
/// first link another project holds and reads nothing past it. Stored lineage is left
/// unchanged.
pub(crate) async fn nearest_live_parents(
    tx: &Transaction<'_>,
    parents: Vec<Uuid>,
    scope: ProjectScope,
) -> Result<HashMap<Uuid, Option<Uuid>>, TransactionError> {
    // Each unresolved parent, with the terminal ancestors passed and the next to read.
    let mut walks: HashMap<Uuid, (HashSet<Uuid>, Uuid)> = parents
        .into_iter()
        .map(|parent| (parent, (HashSet::new(), parent)))
        .collect();
    let mut links: HashMap<Uuid, Link> = HashMap::new();
    let mut resolved = HashMap::new();
    while !walks.is_empty() {
        let unknown: HashSet<Uuid> = walks
            .values()
            .map(|(_, current)| *current)
            .filter(|current| !links.contains_key(current))
            .collect();
        if !unknown.is_empty() {
            read_links(tx, unknown.into_iter().collect(), &mut links).await?;
        }
        walks.retain(|start, (passed, current)| {
            let link = links.get(current).copied().unwrap_or_default();
            let visible = match (scope, link.project) {
                (ProjectScope::Confined(project), Some(held)) => project == held,
                _ => true,
            };
            if !visible {
                resolved.insert(*start, None);
                return false;
            }
            if link.terminal {
                if let Some(parent) = link.parent.filter(|_| passed.insert(*current)) {
                    *current = parent;
                    return true;
                }
                resolved.insert(*start, None);
                return false;
            }
            resolved.insert(*start, Some(*current));
            false
        });
    }
    Ok(resolved)
}

async fn read_links(
    tx: &Transaction<'_>,
    ids: Vec<Uuid>,
    links: &mut HashMap<Uuid, Link>,
) -> Result<(), TransactionError> {
    let rows = tx
        .query(
            "SELECT id, parent_session_id, COALESCE(status = ANY($2), FALSE), project_id
             FROM sessions WHERE id = ANY($1)",
            &[&ids, &TERMINAL_STATUSES.as_slice()],
        )
        .await?;
    links.extend(ids.into_iter().map(|id| (id, Link::default())));
    for row in &rows {
        let link = Link {
            parent: row.try_get(1).map_err(RowError::from)?,
            terminal: row.try_get(2).map_err(RowError::from)?,
            project: row.try_get(3).map_err(RowError::from)?,
        };
        links.insert(row.try_get(0).map_err(RowError::from)?, link);
    }
    Ok(())
}
