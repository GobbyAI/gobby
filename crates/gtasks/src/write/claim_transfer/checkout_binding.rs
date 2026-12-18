//! The stored rows that bind a session to its checkout, read before any lock and proven
//! unchanged under the claim's locks.
//!
//! They are the session's project, machine, workspace and workspace generation; the primary
//! checkout of that project on that machine; and, when the workspace is another directory, the
//! one worktree or clone registered for it. This is the selection [`crate::targets::checkout`]
//! makes, except that a worktree being deleted, a clone in cleanup and two matching rows bind
//! nothing.
//!
//! [`CheckoutBinding::read`] resolves path spellings on disk, outside any transaction.
//! [`CheckoutBinding::holds`] rereads the same rows by their keys and never touches the disk. A
//! row that is gone, changed or locked by another writer is no proof: it answers false and never
//! selects another checkout. It does not wait for the checkout rows, so an unrelated update in
//! flight on one of them, or on the primary checkout's `updated_at`, also refuses; a retry
//! succeeds. A root's timestamps are compared because every writer that changes a root advances
//! `updated_at`, which tells when a path moved away and back.

use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::git::overlay_spellings;
use crate::targets::realpath;
use crate::write::{WriteError, column};

const WORKTREE: &str = "SELECT worktree_path FROM worktrees
     WHERE id = $1 AND machine_id = $2 AND project_id = $3
       AND status IS DISTINCT FROM 'deleting' FOR SHARE SKIP LOCKED";
const CLONE: &str = "SELECT clone_path FROM clones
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

struct Overlay {
    /// The statement that rereads this row under a lock.
    reread: &'static str,
    id: Uuid,
    path: String,
}

pub(super) struct CheckoutBinding {
    session: Uuid,
    seat: Seat,
    root: Root,
    /// The registered worktree or clone, when the session does not work at the root.
    overlay: Option<Overlay>,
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
                    .transaction(None, async |tx| registered(tx, &seat, &spellings).await)
                    .await?;
                if found.is_none() {
                    return Ok(None);
                }
                found
            }
        };
        Ok(Some(Self {
            session,
            seat,
            root,
            overlay,
        }))
    }

    /// The checkout's root, as its row spells it.
    pub(super) fn path(&self) -> &str {
        self.overlay
            .as_ref()
            .map_or(&self.root.path, |overlay| &overlay.path)
    }

    /// Whether every row still says what [`Self::read`] read. The rows stay share-locked, so a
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
        let Some(overlay) = &self.overlay else {
            return Ok(true);
        };
        let row = tx
            .query_opt(
                overlay.reread,
                &[&overlay.id, &self.seat.machine, &self.seat.project],
            )
            .await?;
        Ok(match row {
            Some(row) => column::<String>(&row, 0)? == overlay.path,
            None => false,
        })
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

/// The one worktree or clone of the seat's project and machine registered under `spellings`.
async fn registered(
    tx: &Transaction<'_>,
    seat: &Seat,
    spellings: &[String],
) -> Result<Option<Overlay>, WriteError> {
    let rows = tx
        .query(
            "SELECT true, id, worktree_path FROM worktrees
             WHERE machine_id = $1 AND project_id = $2 AND worktree_path = ANY($3)
               AND status IS DISTINCT FROM 'deleting'
             UNION ALL
             SELECT false, id, clone_path FROM clones
             WHERE machine_id = $1 AND project_id = $2 AND clone_path = ANY($3)
               AND status IS DISTINCT FROM 'cleanup'",
            &[&seat.machine, &seat.project, &spellings],
        )
        .await?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    Ok(Some(Overlay {
        reread: if column(row, 0)? { WORKTREE } else { CLONE },
        id: column(row, 1)?,
        path: column(row, 2)?,
    }))
}
