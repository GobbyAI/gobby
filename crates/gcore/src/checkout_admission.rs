//! Admission to a machine-local managed checkout. The advisory key belongs to
//! the canonical root across row replacements. A row and its on-disk identity
//! are separate proofs, rechecked after acquiring that key.

use std::path::{Path, PathBuf};

use tokio_postgres::Row;
use uuid::Uuid;

use crate::deployment::resolve_user_path;
use crate::host_usage::file_identity;
use crate::postgres_pool::{FromRow, RowError, Transaction, TransactionError};

#[cfg(all(unix, feature = "child-process"))]
pub mod removal;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Worktree,
    Clone,
}

/// The admitted checkout and whether a supplied comparison path belongs to it.
pub struct PathAdmission {
    pub kind: Kind,
    pub id: Uuid,
    pub matches_path: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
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
    Ok(admit_matching_path(tx, machine, project, path, None)
        .await?
        .map(|selected| (selected.kind, selected.id)))
}

/// Require an existing binding to name the same managed checkout before taking its key.
pub async fn admit_matching_path(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    path: &str,
    matching: Option<&str>,
) -> Result<Option<PathAdmission>, Error> {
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
    let matching = matching.map(PathBuf::from);
    let (selected, entries) = tokio::task::spawn_blocking(move || {
        let selected = candidate(&entries, &selection_path)?;
        Ok::<_, Error>((selected, entries))
    })
    .await
    .map_err(|_| Error::Stale)??;
    let Some(admitted) = selected else {
        return Ok(None);
    };
    if admitted.entry.project != project {
        return Err(Error::Stale);
    }
    Key::new(machine, &admitted.root)?.try_acquire(tx).await?;
    let statement = match admitted.entry.kind {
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
        .query_opt_as::<Entry>(statement, &[&admitted.entry.id, &machine, &project])
        .await?;
    if selected.as_ref() != Some(&admitted.entry) {
        return Err(Error::Stale);
    }
    let (kind, id) = (admitted.entry.kind, admitted.entry.id);
    let matches_path = tokio::task::spawn_blocking(move || -> Result<bool, Error> {
        if let Some(matching) = matching.as_deref() {
            if !matching.is_absolute() {
                return Err(Error::Stale);
            }
            if candidate(&entries, matching)?.is_none_or(|matched| {
                matched.entry.id != admitted.entry.id
                    || matched.entry.kind != admitted.entry.kind
                    || matched.root != admitted.root
            }) {
                admitted.confirm(&path, None)?;
                return Ok(false);
            }
        }
        admitted.confirm(&path, matching.as_deref())?;
        Ok(true)
    })
    .await
    .map_err(|_| Error::Stale)??;
    Ok(Some(PathAdmission {
        kind,
        id,
        matches_path,
    }))
}

fn candidate(entries: &[Entry], path: &Path) -> Result<Option<Candidate>, Error> {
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
        best = Some(Candidate {
            entry: entry.clone(),
            root,
            stamp,
        });
    }
    Ok(best)
}

impl Candidate {
    fn confirm(self, path: &Path, matching: Option<&Path>) -> Result<(), Error> {
        let root = resolve_user_path(Path::new(&self.entry.path));
        if !matches!(
            self.entry.status.as_deref(),
            Some("active" | "merged" | "cleanup")
        ) || root != self.root
            || !resolve_user_path(path).starts_with(&root)
            || matching.is_some_and(|path| !resolve_user_path(path).starts_with(&root))
            || self.stamp.is_none()
            || DirectoryStamp::observe(&root) != self.stamp
        {
            return Err(Error::Stale);
        }
        Ok(())
    }
}

/// Read current occupancy while the caller holds admission to the checkout.
/// A terminal run in a dispatch or stop phase still owns the path it may use.
pub async fn occupied(
    tx: &Transaction<'_>,
    machine: Uuid,
    worktree: Option<Uuid>,
    bound_session: Option<Uuid>,
    path: &str,
) -> Result<bool, TransactionError> {
    occupied_except(tx, machine, worktree, bound_session, path, None).await
}

pub async fn occupied_except(
    tx: &Transaction<'_>,
    machine: Uuid,
    worktree: Option<Uuid>,
    bound_session: Option<Uuid>,
    path: &str,
    leaving_session: Option<Uuid>,
) -> Result<bool, TransactionError> {
    occupied_paths(
        tx,
        machine,
        worktree,
        bound_session,
        path,
        leaving_session,
        None,
    )
    .await
}

/// An existing binding counts only while this session is a live checkout occupant.
pub async fn occupied_by_session(
    tx: &Transaction<'_>,
    machine: Uuid,
    session: Uuid,
    path: &str,
) -> Result<bool, TransactionError> {
    occupied_paths(tx, machine, None, Some(session), path, None, Some(session)).await
}

async fn occupied_paths(
    tx: &Transaction<'_>,
    machine: Uuid,
    worktree: Option<Uuid>,
    bound_session: Option<Uuid>,
    path: &str,
    leaving_session: Option<Uuid>,
    required_session: Option<Uuid>,
) -> Result<bool, TransactionError> {
    let rows = tx
        .query(
            "SELECT s.workspace_path, COALESCE(s.id = $3, false) FROM sessions s
             WHERE s.machine_id = $1
               AND s.id IS DISTINCT FROM $4
               AND ($5::uuid IS NULL OR s.id = $5)
               AND s.status IN ('active','paused','waiting','idle','interrupted',
                                'awaiting_input','awaiting_approval','awaiting_handoff')
               AND NOT EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id = s.id)
             UNION ALL
             SELECT s.workspace_path, COALESCE(r.worktree_id = $2 OR s.id = $3, false)
             FROM agent_runs r LEFT JOIN sessions s ON s.id = r.child_session_id
             WHERE r.machine_id = $1
               AND ($5::uuid IS NULL OR s.id = $5)
               AND (r.status IN ('queued','pending','running')
                    OR r.resume_metadata_json ->> 'native_spawn_phase'
                       IN ('prepare','requested','uncertain','stop','stop_retry','retire'))",
            &[
                &machine,
                &worktree,
                &bound_session,
                &leaving_session,
                &required_session,
            ],
        )
        .await?;
    let mut paths = Vec::new();
    for row in rows {
        if row.try_get::<_, bool>(1)? {
            return Ok(true);
        }
        if let Some(path) = row.try_get::<_, Option<String>>(0)? {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                paths.push(path);
            }
        }
    }
    if paths.is_empty() {
        return Ok(false);
    }
    let root = PathBuf::from(path);
    Ok(tokio::task::spawn_blocking(move || {
        let root = resolve_user_path(&root);
        paths
            .iter()
            .any(|path| resolve_user_path(path).starts_with(&root))
    })
    .await
    .unwrap_or(true))
}
