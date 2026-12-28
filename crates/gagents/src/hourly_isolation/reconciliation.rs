//! Read-only checkout discovery followed by fenced registration writes.

use std::{
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use gobby_core::{
    checkout_admission::{self, Error as CheckoutError, Key},
    domain_error::DomainError,
    family::FamilyContext,
    git_child::{GitExit, run_git},
    postgres_pool::{FenceCapture, LockTarget, Pool},
};
use uuid::Uuid;

use crate::{
    deletion::{Kind, WriteError},
    effects::{InspectedCheckout, LocalCheckoutInspection, MachineEffects},
};

struct ReconciliationLock(Uuid);

impl LockTarget for ReconciliationLock {
    fn priority(&self) -> i32 {
        550
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("isolation_registry_reconciliation:{}", self.0)]
    }
}

struct Project {
    id: Uuid,
    name: String,
    source: PathBuf,
}

pub(super) async fn run(
    ctx: &FamilyContext,
    pool: &Pool,
    machine: Uuid,
    stopped: &(impl Fn() -> bool + Sync),
) -> Result<u64> {
    let effects = ctx
        .extension::<Arc<dyn MachineEffects>>()
        .context("isolation reconciliation needs checkout inspection")?;
    let conn = pool.get().await?;
    let projects = conn
        .query(
            "SELECT p.id, p.name, pc.root_path FROM project_checkouts pc
             JOIN projects p ON p.id=pc.project_id WHERE pc.machine_id=$1 ORDER BY p.id",
            &[&machine],
        )
        .await?;
    drop(conn);

    let mut count = 0;
    for row in projects {
        if stopped() {
            break;
        }
        let project = Project {
            id: row.try_get(0)?,
            name: row.try_get(1)?,
            source: PathBuf::from(row.try_get::<_, String>(2)?),
        };
        if ignored(&project.name) || !single_component(&project.name) {
            continue;
        }
        for kind in [Kind::Worktree, Kind::Clone] {
            let home = ctx.home().to_path_buf();
            let source = project.source.clone();
            let name = project.name.clone();
            let paths =
                tokio::task::spawn_blocking(move || discover(kind, &home, &name, &source)).await?;
            for path in paths {
                if stopped() {
                    return Ok(count);
                }
                let Some(identity) = observe_checkout(path.clone()).await else {
                    continue;
                };
                let request = LocalCheckoutInspection {
                    project_id: project.id,
                    project_name: project.name.clone(),
                    mode: kind.mode(),
                    path: path.clone(),
                    source_root: project.source.clone(),
                };
                let Ok(inspected) = effects
                    .local_checkout_inspect_for_reconciliation(request)
                    .await
                else {
                    continue;
                };
                if inspected.path == path
                    && let Some(_guard) = effects.local_checkout_removal_guard(path).await
                {
                    match register(pool, kind, machine, &project, &inspected, identity).await {
                        Ok(registered) => count += registered,
                        Err(WriteError(_, Some(kind))) if !FenceCapture::current_refused() => {
                            tracing::warn!(project_id = %project.id, error_kind = kind, "Checkout registration failed");
                        }
                        Err(WriteError(error, _)) => return Err(error.into()),
                    }
                }
            }
        }
    }
    Ok(count)
}

fn ignored(name: &str) -> bool {
    name.starts_with("_orphaned") || name.starts_with("_migrated")
}

fn single_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn discover(kind: Kind, home: &Path, name: &str, source: &Path) -> Vec<PathBuf> {
    let (managed, candidates) = match kind {
        Kind::Worktree => (home.join("worktrees"), linked_worktrees(source)),
        Kind::Clone => {
            let root = home.join("clones").join(name);
            let candidates = fs::read_dir(&root)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            (root, candidates)
        }
    };
    candidates
        .into_iter()
        .filter(|path| {
            path.strip_prefix(&managed).is_ok_and(|relative| {
                let min_components = if matches!(kind, Kind::Worktree) { 2 } else { 1 };
                relative.components().count() >= min_components
                    && relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
            }) && path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| !ignored(name))
                && path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical == *path)
                && path
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir() && !meta.is_symlink())
                && (matches!(kind, Kind::Worktree)
                    || path
                        .join(".git")
                        .symlink_metadata()
                        .is_ok_and(|meta| meta.is_dir() && !meta.is_symlink()))
        })
        .collect()
}

fn linked_worktrees(source: &Path) -> Vec<PathBuf> {
    let args = ["worktree", "list", "--porcelain", "-z"].map(Into::into);
    let Ok(output) = run_git(source, &args, None, Duration::from_secs(10)) else {
        return Vec::new();
    };
    if output.status != GitExit::Code(0) {
        return Vec::new();
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    text.split("\0\0")
        .skip(1)
        .filter_map(|entry| {
            let mut fields = entry.split('\0');
            let path = fields.next()?.strip_prefix("worktree ")?;
            (!fields.any(|field| field == "bare" || field.starts_with("prunable")))
                .then(|| PathBuf::from(path))
        })
        .collect()
}

async fn register(
    pool: &Pool,
    kind: Kind,
    machine: Uuid,
    project: &Project,
    inspected: &InspectedCheckout,
    identity: CheckoutObservation,
) -> Result<u64, WriteError> {
    let Some(path) = inspected.path.to_str() else {
        return Ok(0);
    };
    let Some(root) = project.source.to_str() else {
        return Ok(0);
    };
    let key = Key::new(machine, &inspected.path).map_err(DomainError::internal)?;
    pool.fenced_transaction(None, async |tx| {
        match key.try_acquire(tx).await {
            Ok(()) => (),
            Err(CheckoutError::Busy | CheckoutError::Stale) => return Ok(0),
            Err(CheckoutError::Transaction(error)) => return Err(error.into()),
        }
        tx.acquire_lock(&ReconciliationLock(machine)).await?;
        let source = tx
            .query_opt(
                "SELECT 1 FROM project_checkouts WHERE project_id=$1 AND machine_id=$2
                 AND root_path=$3 FOR SHARE",
                &[&project.id, &machine, &root],
            )
            .await
            .map_err(WriteError::row_statement)?;
        if source.is_none()
            || !checkout_is_current(identity).await
            || checkout_admission::occupied(tx, machine, None, None, path).await?
            || !tokio::fs::symlink_metadata(&inspected.path)
                .await
                .is_ok_and(|entry| entry.is_dir() && !entry.is_symlink())
            || !tokio::fs::canonicalize(&inspected.path)
                .await
                .is_ok_and(|current| current == inspected.path)
        {
            return Ok(0);
        }
        match kind {
            Kind::Worktree => tx.execute(
                "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name,
                                       base_branch,last_activity_at)
                 SELECT gen_random_uuid(),$1,$2,$3,$4,$5,now()
                 WHERE NOT EXISTS (SELECT 1 FROM worktrees WHERE worktree_path=$3)
                 ON CONFLICT (machine_id,worktree_path) DO NOTHING",
                &[&project.id, &machine, &path, &inspected.branch_name, &inspected.base_branch],
            ).await,
            Kind::Clone => tx.execute(
                "INSERT INTO clones (id,project_id,machine_id,clone_path,branch_name,base_branch,remote_url)
                 VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,$6)
                 ON CONFLICT (machine_id,clone_path) DO NOTHING",
                &[&project.id, &machine, &path, &inspected.branch_name,
                  &inspected.base_branch, &inspected.remote_url],
            ).await,
        }.map_err(WriteError::row_statement)
    }).await
}

#[cfg(unix)]
type CheckoutObservation = gobby_core::git_checkout::CheckoutIdentity;
#[cfg(not(unix))]
type CheckoutObservation = ();

#[cfg(unix)]
async fn observe_checkout(path: PathBuf) -> Option<CheckoutObservation> {
    tokio::task::spawn_blocking(move || CheckoutObservation::at_path(&path).ok())
        .await
        .ok()?
}

#[cfg(not(unix))]
async fn observe_checkout(_path: PathBuf) -> Option<CheckoutObservation> {
    None
}

#[cfg(unix)]
async fn checkout_is_current(identity: CheckoutObservation) -> bool {
    tokio::task::spawn_blocking(move || identity.is_current())
        .await
        .unwrap_or(false)
}

#[cfg(not(unix))]
async fn checkout_is_current(_identity: CheckoutObservation) -> bool {
    false
}
