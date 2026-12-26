//! Admission to a machine-local managed checkout. The advisory key belongs to
//! the canonical root across row replacements. A row and its on-disk identity
//! are separate proofs, rechecked after acquiring that key.

use std::path::{Path, PathBuf};

use tokio_postgres::Row;
use uuid::Uuid;

use crate::deployment::resolve_user_path;
use crate::host_usage::file_identity;
use crate::postgres_pool::{FromRow, RowError, Transaction, TransactionError};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the checkout is busy")]
    Busy,
    #[error("the selected checkout is missing, retiring, or no longer matches")]
    Stale,
    #[error(transparent)]
    Transaction(#[from] TransactionError),
}

/// Stable admission key, ordered before task and session locks (priority 50).
/// Never wait for it inside a transaction that may already hold other locks.
pub struct Key(String);

impl Key {
    pub fn new(machine: Uuid, canonical_root: &Path) -> Result<Self, Error> {
        let path = canonical_root.to_str().ok_or(Error::Stale)?;
        Ok(Self(format!("checkout-admission:{machine}:{path}")))
    }

    pub async fn try_acquire(&self, tx: &Transaction<'_>) -> Result<(), Error> {
        let row = tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))",
                &[&self.0],
            )
            .await?;
        let acquired: bool = row.try_get(0).map_err(TransactionError::from)?;
        if acquired { Ok(()) } else { Err(Error::Busy) }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Worktree,
    Clone,
}

#[derive(Debug, Eq, PartialEq)]
struct Entry {
    id: Uuid,
    kind: Kind,
    project: Uuid,
    path: String,
    status: Option<String>,
}

impl FromRow for Entry {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get(0)?,
            kind: if row.try_get(1)? {
                Kind::Clone
            } else {
                Kind::Worktree
            },
            project: row.try_get(2)?,
            path: row.try_get(3)?,
            status: row.try_get(4)?,
        })
    }
}

/// The directory and its `.git` entry must both survive admission. Destructive
/// operations additionally prove the held Git metadata, configuration and refs.
#[derive(Debug, Eq, PartialEq)]
pub struct DirectoryStamp {
    root: (u64, u64),
    git: (u64, u64),
}

impl DirectoryStamp {
    pub fn observe(path: &Path) -> Option<Self> {
        let git = path.join(".git");
        let root_type = path.symlink_metadata().ok()?.file_type();
        let git_type = git.symlink_metadata().ok()?.file_type();
        if !root_type.is_dir() || !(git_type.is_dir() || git_type.is_file()) {
            return None;
        }
        Some(Self {
            root: file_identity(path)?,
            git: file_identity(&git)?,
        })
    }
}

struct Candidate {
    entry: Entry,
    root: PathBuf,
    stamp: Option<DirectoryStamp>,
}

/// Admit the innermost matching managed root, including path-only checkouts.
/// `Ok(None)` identifies an unmanaged path and takes no advisory lock.
pub async fn admit_path(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    path: &str,
) -> Result<Option<(Kind, Uuid)>, Error> {
    if path.is_empty() || !Path::new(path).is_absolute() {
        return Ok(None);
    }
    let entries = tx
        .query_as::<Entry>(
            "SELECT id, false, project_id, worktree_path, status FROM worktrees
             WHERE machine_id = $1
             UNION ALL
             SELECT id, true, project_id, clone_path, status FROM clones
             WHERE machine_id = $1",
            &[&machine],
        )
        .await?;
    if entries.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(path);
    let selection_path = path.clone();
    let candidate = tokio::task::spawn_blocking(move || candidate(entries, &selection_path))
        .await
        .map_err(|_| Error::Stale)??;
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    if candidate.entry.project != project {
        return Err(Error::Stale);
    }
    Key::new(machine, &candidate.root)?.try_acquire(tx).await?;
    let statement = match candidate.entry.kind {
        Kind::Worktree => {
            "SELECT id, false, project_id, worktree_path, status FROM worktrees
             WHERE id = $1 AND machine_id = $2 AND project_id = $3"
        }
        Kind::Clone => {
            "SELECT id, true, project_id, clone_path, status FROM clones
             WHERE id = $1 AND machine_id = $2 AND project_id = $3"
        }
    };
    let selected = tx
        .query_opt_as::<Entry>(statement, &[&candidate.entry.id, &machine, &project])
        .await?;
    if selected.as_ref() != Some(&candidate.entry) {
        return Err(Error::Stale);
    }
    let identity = (candidate.entry.kind, candidate.entry.id);
    tokio::task::spawn_blocking(move || candidate.confirm(&path))
        .await
        .map_err(|_| Error::Stale)??;
    Ok(Some(identity))
}

fn candidate(entries: Vec<Entry>, path: &Path) -> Result<Option<Candidate>, Error> {
    let path = resolve_user_path(path);
    let mut best: Option<Candidate> = None;
    for entry in entries {
        let registered = Path::new(&entry.path);
        if !registered.is_absolute() {
            continue;
        }
        let root = resolve_user_path(registered);
        if !path.starts_with(&root) {
            continue;
        }
        if let Some(previous) = &best {
            if previous.root == root {
                return Err(Error::Stale);
            }
            if previous.root.starts_with(&root) {
                continue;
            }
        }
        let stamp = DirectoryStamp::observe(&root);
        best = Some(Candidate { entry, root, stamp });
    }
    Ok(best)
}

impl Candidate {
    fn confirm(self, path: &Path) -> Result<(), Error> {
        let root = resolve_user_path(Path::new(&self.entry.path));
        if !matches!(
            self.entry.status.as_deref(),
            Some("active" | "merged" | "cleanup")
        ) || root != self.root
            || !resolve_user_path(path).starts_with(&root)
            || self.stamp.is_none()
            || DirectoryStamp::observe(&root) != self.stamp
        {
            return Err(Error::Stale);
        }
        Ok(())
    }
}
