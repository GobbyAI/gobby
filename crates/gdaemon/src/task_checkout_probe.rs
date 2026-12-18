//! The Git-backed [`CheckoutProbe`] of the native task claim tools.
//!
//! Dormant: nothing binds it until the Tasks tools are activated.
//!
//! [`CheckoutProbe::holder_checkout`] ports `_uncommitted_refusal`
//! (`src/gobby/mcp_proxy/tools/tasks/_claim_release.py:57-102`) with
//! `checkout_owned_by_other_claim` (`workflows/checkout_task_attribution.py:88-102`) and
//! `is_ignorable_attributed_root` (`tasks/attributed_roots.py:15-91`). It judges the holder's
//! [`HolderEvidence`] alone and reads no rows; the transfer compares that evidence again under
//! its lock.
//!
//! Declared differences from Python: a ledger entry Python skips (a wrong shape, a relative
//! root, a path that leaves its root) is unresolved instead of clean; both sides of a rename
//! are reported, and a name Git would quote is reported as it is; and one path that cannot be
//! read inside the root, through a linked folder included, voids the whole fingerprint read,
//! where Python follows the link or leaves the path out.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::held_directory;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::dirty_paths;
use gobby_tasks::targets;
use gobby_tasks::write::claim_transfer::{
    CheckoutProbe, CheckoutState, Fingerprint, FingerprintRead, HolderEvidence,
};
use gobby_workflows::engine::observers::normalize_task_checkout_root;
use serde_json::Value;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::hook_handlers::shell_receipts::held_fingerprint;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Reads checkouts registered on one machine.
pub struct GitCheckoutProbe {
    pool: Arc<Pool>,
    git: DaemonGit,
    machine: Uuid,
}

impl GitCheckoutProbe {
    /// `machine` is this machine's id; a session of another machine is never inspected.
    pub fn new(pool: Arc<Pool>, git: DaemonGit, machine: Uuid) -> Self {
        Self { pool, git, machine }
    }

    /// The task's dirty attributed files, or `None` when a checkout cannot be verified.
    async fn dirty(&self, evidence: &HolderEvidence) -> Result<Option<Vec<String>>> {
        if evidence.project().is_none() {
            return Ok(None);
        }
        let held = evidence.clone();
        let Some(roots) = spawn_blocking(move || inspected_roots(&held)).await? else {
            return Ok(None);
        };
        let mut dirty = Vec::new();
        for (root, paths) in roots {
            match dirty_paths(&self.git, Path::new(&root), &paths).await {
                Some(found) => dirty.extend(found.iter().map(|path| format!("{root}/{path}"))),
                None if self.ignorable(evidence, &root).await? => {}
                None => return Ok(None),
            }
        }
        Ok(Some(dirty))
    }

    /// `is_ignorable_attributed_root`: a root that is no Git checkout and that nothing
    /// registers cannot hold the task's uncommitted work. Any doubt answers false.
    async fn ignorable(&self, evidence: &HolderEvidence, root: &str) -> Result<bool> {
        let Some(canonical) = resolved(root).await? else {
            return Ok(false);
        };
        let marker = Path::new(&canonical).join(".git");
        if !matches!(
            spawn_blocking(move || marker.try_exists()).await?,
            Ok(false)
        ) {
            return Ok(false);
        }
        let Some(registered) = evidence.aliases(&[root, &canonical]) else {
            return Ok(false);
        };
        let primary = evidence.primary();
        if let Some(primary) = primary
            && resolved(primary).await?.as_ref() == Some(&canonical)
        {
            return Ok(false);
        }
        for deleting in registered {
            if !deleting || !self.deletion_completed(primary, &canonical).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `_deletion_completed` for a row already marked deleting: the tree is gone from disk and
    /// from Git's own list. Any doubt answers false.
    async fn deletion_completed(&self, primary: Option<&str>, canonical: &str) -> Result<bool> {
        let Some(primary) = primary else {
            return Ok(false);
        };
        let request = GitRequest::new(
            primary,
            ["worktree", "list", "--porcelain", "-z"],
            GIT_TIMEOUT,
        );
        let GitOutcome::Exited {
            code: 0, stdout, ..
        } = self.git.run(request).await
        else {
            return Ok(false);
        };
        let Ok(listed) = String::from_utf8(stdout) else {
            return Ok(false);
        };
        let canonical = canonical.to_owned();
        Ok(spawn_blocking(move || {
            let mut trees = listed
                .split('\0')
                .filter_map(|field| field.strip_prefix("worktree "))
                .map(normalize_task_checkout_root)
                .peekable();
            trees.peek().is_some()
                && trees.all(|tree| tree.is_some_and(|tree| tree != canonical))
                && matches!(
                    std::fs::symlink_metadata(&canonical),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound
                )
        })
        .await?)
    }

    /// [`targets::checkout`] for the recipient: its project's checkout on this machine, or the
    /// worktree or clone registered for its workspace.
    async fn recipient_root(&self, recipient: &str) -> Result<Option<String>> {
        let session = Uuid::parse_str(recipient)?;
        let selected = self
            .pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let Some(row) = tx
                    .query_opt(
                        "SELECT project_id::text FROM sessions WHERE id = $1",
                        &[&session],
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let Some(project) = row.try_get::<_, Option<String>>(0)? else {
                    return Ok(None);
                };
                Ok(
                    targets::checkout(tx, &project, Some(recipient), self.machine)
                        .await?
                        .ok(),
                )
            })
            .await?;
        selected
            .map(|root| root.into_os_string().into_string().ok())
            .map(|root| root.context("checkout root is not text"))
            .transpose()
    }
}

/// `normalize_task_checkout_root` off the async thread.
async fn resolved(root: &str) -> Result<Option<String>> {
    let root = root.to_owned();
    Ok(spawn_blocking(move || normalize_task_checkout_root(&root)).await?)
}

/// The task's attributed files by root, without roots owned by another leaf task the holder
/// has claimed, or `None` when the ledger cannot be read in full.
fn inspected_roots(holder: &HolderEvidence) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let (task, variables) = (holder.task_id(), holder.variables());
    let mut roots = BTreeMap::<String, BTreeSet<String>>::new();
    for ledger in [
        "task_edited_file_checkouts",
        "task_edited_file_checkouts_history",
    ] {
        let Some(checkouts) = entry(variables, ledger, task)? else {
            continue;
        };
        for (root, files) in checkouts.as_object()? {
            let root = normalize_task_checkout_root(root)?;
            roots.entry(root).or_default().extend(paths(files)?);
        }
    }
    if let Some(files) = entry(variables, "task_edited_files", task)? {
        let mut rootless = paths(files)?;
        rootless.retain(|path| !roots.values().any(|files| files.contains(path)));
        if !rootless.is_empty() {
            let root = normalize_task_checkout_root(holder.workspace()?)?;
            roots.entry(root).or_default().extend(rootless);
        }
    }
    // A registration whose path cannot be resolved names no root. A root registered twice has
    // no single owner.
    let mut owners = BTreeMap::<String, Option<&str>>::new();
    let registered = holder.owners();
    for (path, owner) in &registered {
        let Some(path) = normalize_task_checkout_root(path) else {
            continue;
        };
        owners
            .entry(path)
            .and_modify(|owner| *owner = None)
            .or_insert(owner.as_deref());
    }
    let claimed = &variables["claimed_tasks"];
    roots.retain(|root, files| {
        let owner = owners.get(root).copied().flatten();
        !files.is_empty()
            && !owner.is_some_and(|owner| owner != task && claimed.get(owner).is_some())
    });
    Some(roots)
}

/// One task's entry of a ledger: `Some(None)` when there is none, `None` for a wrong shape.
fn entry<'a>(variables: &'a Value, ledger: &str, task: &str) -> Option<Option<&'a Value>> {
    match variables.get(ledger) {
        None | Some(Value::Null) => Some(None),
        Some(Value::Object(tasks)) => Some(tasks.get(task).filter(|entry| !entry.is_null())),
        Some(_) => None,
    }
}

/// Attributed paths, every one of them inside its root.
fn paths(files: &Value) -> Option<BTreeSet<String>> {
    files
        .as_array()?
        .iter()
        .map(|file| {
            let file = file.as_str().filter(|file| !file.is_empty())?;
            Path::new(file)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                .then(|| file.to_owned())
        })
        .collect()
}

/// Every path below `root`, read through one held descriptor without following a link, then
/// checked against the same root once the reads are done.
fn fingerprints(root: &Path, paths: BTreeSet<String>) -> Option<BTreeMap<String, Fingerprint>> {
    let held = held_directory::open(root).ok()?;
    if root.canonicalize().ok()? != root || !held_directory::still_names(root, &held) {
        return None;
    }
    let directory: OwnedFd = held.try_clone().ok()?.into();
    let read = paths
        .into_iter()
        .map(|path| {
            let digest = held_fingerprint(&directory, &path)?;
            Some((
                path,
                digest.map_or(Fingerprint::Absent, Fingerprint::Present),
            ))
        })
        .collect::<Option<_>>()?;
    held_directory::still_names(root, &held).then_some(read)
}

impl CheckoutProbe for GitCheckoutProbe {
    fn holder_checkout<'a>(&'a self, evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async move {
            match self.dirty(evidence).await {
                Ok(Some(dirty)) if dirty.is_empty() => CheckoutState::Clean,
                Ok(Some(dirty)) => CheckoutState::Dirty(dirty),
                Ok(None) => CheckoutState::Unresolved,
                Err(error) => {
                    tracing::warn!(%error, "holder checkout read failed");
                    CheckoutState::Unresolved
                }
            }
        })
    }

    fn recipient_checkout<'a>(&'a self, recipient: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            self.recipient_root(recipient)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "recipient checkout read failed");
                    None
                })
        })
    }

    fn recipient_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, FingerprintRead> {
        Box::pin(async move {
            let (root, paths) = (PathBuf::from(root), paths.clone());
            match spawn_blocking(move || fingerprints(&root, paths)).await {
                Ok(Some(read)) => FingerprintRead::Observed(read),
                Ok(None) | Err(_) => FingerprintRead::Unavailable,
            }
        })
    }
}
