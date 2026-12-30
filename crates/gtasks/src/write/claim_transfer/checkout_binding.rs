//! The stored rows that bind a session to its checkout, read before any lock and proven
//! unchanged under the claim's locks.
//!
//! They are the session's project, machine, workspace and workspace generation; the primary
//! checkout of that project on that machine; and, when the workspace is another directory, the
//! one worktree or clone registered for it. This is the selection [`crate::targets::checkout`]
//! makes, except that a worktree being deleted, a clone in cleanup and two matching rows bind
//! nothing. A claim can also observe an exact registered sibling path for that project and machine.
//!
//! [`CheckoutBinding::read`] resolves path spellings on disk, outside any transaction.
//! [`CheckoutBinding::holds`] rereads the same rows by their keys and never touches the disk. A
//! row that is gone, changed or locked by another writer is no proof: it answers false and never
//! selects another checkout. It does not wait for the checkout rows, so an unrelated update in
//! flight on one of them, or on the primary checkout's `updated_at`, also refuses; a retry
//! succeeds. A root's timestamps are compared because every writer that changes a root advances
//! `updated_at`, which tells when a path moved away and back.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::git::overlay_spellings;
use crate::targets::realpath;
use crate::write::{WriteError, column};

const WORKTREE: &str = "SELECT worktree_path, status, extract(epoch FROM created_at)::text,
        extract(epoch FROM updated_at)::text FROM worktrees
     WHERE id = $1 AND machine_id = $2 AND project_id = $3
       AND status IS DISTINCT FROM 'deleting' FOR SHARE SKIP LOCKED";
const CLONE: &str = "SELECT clone_path, status, extract(epoch FROM created_at)::text,
        extract(epoch FROM updated_at)::text FROM clones
     WHERE id = $1 AND machine_id = $2 AND project_id = $3
       AND status IS DISTINCT FROM 'cleanup' FOR SHARE SKIP LOCKED";

#[derive(PartialEq)]
struct Seat {
    project: Option<Uuid>,
    machine: Option<Uuid>,
    workspace: Option<String>,
    generation: i32,
}

#[derive(PartialEq)]
struct Root {
    path: String,
    /// Epoch seconds, which do not depend on a connection's time zone.
    created: String,
    updated: String,
}

pub(super) struct Overlay {
    /// The statement that rereads this row under a lock.
    reread: &'static str,
    id: Uuid,
    path: String,
    status: Option<String>,
    created: String,
    updated: String,
}

pub(super) struct CheckoutBinding {
    session: Uuid,
    seat: Seat,
    root: Root,
    /// The registered worktree or clone, when the session does not work at the root.
    overlay: Option<Overlay>,
    siblings: Vec<Overlay>,
}

impl CheckoutBinding {
    /// The session's binding as stored now, or `None` when its rows name no single checkout.
    pub(super) async fn read(pool: &Pool, session: Uuid) -> Result<Option<Self>, WriteError> {
        let stored = pool
            .transaction(None, async |tx| -> Result<_, WriteError> {
                let Some(seat) = seat(tx, session, "").await? else {
                    return Ok(None);
                };
                Ok(root(tx, &seat, "").await?.map(|root| (seat, root)))
            })
            .await?;
        let Some((seat, root)) = stored else {
            return Ok(None);
        };
        let elsewhere = seat
            .workspace
            .as_deref()
            .filter(|path| !path.is_empty() && realpath(path) != realpath(&root.path));
        let overlay = match elsewhere {
            None => None,
            Some(workspace) => {
                let spellings = overlay_spellings(workspace);
                let found = pool
                    .transaction(None, async |tx| {
                        registered_overlays(tx, &seat, &spellings).await
                    })
                    .await?;
                let Ok([overlay]) = <[_; 1]>::try_from(found) else {
                    return Ok(None);
                };
                Some(overlay)
            }
        };
        Ok(Some(Self {
            session,
            seat,
            root,
            overlay,
            siblings: Vec::new(),
        }))
    }

    /// The checkout's root, as its row spells it.
    pub(super) fn path(&self) -> &str {
        self.overlay
            .as_ref()
            .map_or(&self.root.path, |overlay| &overlay.path)
    }

    pub(super) fn primary_path(&self) -> &str {
        &self.root.path
    }

    /// Find unambiguous, exact registrations without resolving ledger paths on disk.
    pub(super) async fn registered_siblings(
        &self,
        pool: &Pool,
        paths: &[String],
    ) -> Result<BTreeMap<String, Overlay>, WriteError> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        let overlays = pool
            .transaction(None, async |tx| {
                registered_overlays(tx, &self.seat, paths).await
            })
            .await?;
        let mut by_path = BTreeMap::new();
        for overlay in overlays {
            by_path
                .entry(overlay.path.clone())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(overlay));
        }
        Ok(by_path
            .into_iter()
            .filter_map(|(path, overlay)| Some((path, overlay?)))
            .collect())
    }

    pub(super) fn probed_sibling(&mut self, overlay: Overlay) {
        self.siblings.push(overlay);
    }

    /// Whether the recipient and probed checkout rows still match. The rows stay share-locked, so a
    /// true answer holds until `tx` ends.
    pub(super) async fn holds(&self, tx: &Transaction<'_>) -> Result<bool, WriteError> {
        if seat(tx, self.session, "FOR SHARE").await?.as_ref() != Some(&self.seat)
            || root(tx, &self.seat, "FOR SHARE SKIP LOCKED")
                .await?
                .as_ref()
                != Some(&self.root)
        {
            return Ok(false);
        }
        for overlay in self.overlay.iter().chain(&self.siblings) {
            let row = tx
                .query_opt(
                    overlay.reread,
                    &[&overlay.id, &self.seat.machine, &self.seat.project],
                )
                .await?;
            let Some(row) = row else {
                return Ok(false);
            };
            if column::<String>(&row, 0)? != overlay.path
                || column::<Option<String>>(&row, 1)? != overlay.status
                || column::<String>(&row, 2)? != overlay.created
                || column::<String>(&row, 3)? != overlay.updated
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

async fn seat(
    tx: &Transaction<'_>,
    session: Uuid,
    lock: &'static str,
) -> Result<Option<Seat>, WriteError> {
    let sql = format!(
        "SELECT project_id, machine_id, workspace_path, workspace_generation
         FROM sessions WHERE id = $1 {lock}"
    );
    tx.query_opt(&sql, &[&session])
        .await?
        .map(|row| {
            Ok(Seat {
                project: column(&row, 0)?,
                machine: column(&row, 1)?,
                workspace: column(&row, 2)?,
                generation: column(&row, 3)?,
            })
        })
        .transpose()
}

async fn root(
    tx: &Transaction<'_>,
    seat: &Seat,
    lock: &'static str,
) -> Result<Option<Root>, WriteError> {
    let sql = format!(
        "SELECT root_path, extract(epoch FROM created_at)::text,
                extract(epoch FROM updated_at)::text
         FROM project_checkouts WHERE machine_id = $1 AND project_id = $2 {lock}"
    );
    tx.query_opt(&sql, &[&seat.machine, &seat.project])
        .await?
        .map(|row| {
            Ok(Root {
                path: column(&row, 0)?,
                created: column(&row, 1)?,
                updated: column(&row, 2)?,
            })
        })
        .transpose()
}

/// Eligible worktrees and clones of the seat's project and machine under `spellings`.
async fn registered_overlays(
    tx: &Transaction<'_>,
    seat: &Seat,
    spellings: &[String],
) -> Result<Vec<Overlay>, WriteError> {
    let rows = tx
        .query(
            "SELECT true, id, worktree_path, status, extract(epoch FROM created_at)::text,
                    extract(epoch FROM updated_at)::text FROM worktrees
             WHERE machine_id = $1 AND project_id = $2 AND worktree_path = ANY($3)
               AND status IS DISTINCT FROM 'deleting'
             UNION ALL
             SELECT false, id, clone_path, status, extract(epoch FROM created_at)::text,
                    extract(epoch FROM updated_at)::text FROM clones
             WHERE machine_id = $1 AND project_id = $2 AND clone_path = ANY($3)
               AND status IS DISTINCT FROM 'cleanup'",
            &[&seat.machine, &seat.project, &spellings],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Overlay {
                reread: if column(row, 0)? { WORKTREE } else { CLONE },
                id: column(row, 1)?,
                path: column(row, 2)?,
                status: column(row, 3)?,
                created: column(row, 4)?,
                updated: column(row, 5)?,
            })
        })
        .collect()
}
