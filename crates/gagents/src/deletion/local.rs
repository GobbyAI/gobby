//! The machine-local side of a committed checkout retirement.

use super::*;
use gobby_core::checkout_admission::{Error as CheckoutError, Key};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::project_metadata;

pub(super) fn validate_adoption_project_path(
    project: Uuid,
    project_path: &str,
    source_root: &Path,
) -> Result<Option<String>, DomainError> {
    let requested = Path::new(project_path);
    if !requested.exists() {
        return Ok(Some(format!("Project path does not exist: {project_path}")));
    }
    let canonical = resolve_links(requested).map_err(|_| forbidden())?;
    if resolve_links(source_root).ok().as_ref() != Some(&canonical) {
        return Err(forbidden());
    }
    // The marker confirms the authorized registered root.
    let marker_id = project_metadata::read(&canonical, project_metadata::MAX_LOCK_WAIT)
        .ok()
        .flatten()
        .and_then(|marker| marker.get("id")?.as_str()?.trim().parse::<Uuid>().ok());
    match marker_id {
        Some(id) if id == project => Ok(None),
        Some(_) => Err(forbidden()),
        None => Ok(Some(format!(
            "No .gobby/project.json found in {project_path}"
        ))),
    }
}

#[cfg(unix)]
use gobby_core::checkout_admission::removal::{Receipt, Reservation, Witness};

/// Verified hook-owned worktree to retire through the same reservation and Git runner.
pub struct HookCheckoutRemoval<'a> {
    pub machine: Uuid,
    pub project: Uuid,
    pub id: Uuid,
    pub path: &'a Path,
    pub source: &'a Path,
    pub leaving_session: Option<Uuid>,
}

pub async fn remove_hook_checkout(
    pool: &Pool,
    effects: &dyn MachineEffects,
    home: &Path,
    hook: HookCheckoutRemoval<'_>,
) -> Result<(), DomainError> {
    let target = (Kind::Worktree, hook.id);
    let project = Some(hook.project);
    let result = remove_with_services(
        RemovalServices {
            pool,
            effects,
            home,
            local: hook.machine,
            hook: Some(hook),
        },
        target,
        project,
        None,
        Options {
            force: true,
            ..Options::default()
        },
        Removal::Direct(LocalRemovalSurface::Mcp),
    )
    .await
    .map_err(|error| error.0)?;
    match result {
        Outcome::Removed { .. } | Outcome::Missing => Ok(()),
        Outcome::Refused(_) | Outcome::Incomplete(_) => Err(unavailable(
            "Checkout removal was refused or remains incomplete",
        )),
    }
}

pub(super) struct Selected {
    pub project: Uuid,
    pub machine: Uuid,
    pub owner: Option<Uuid>,
    pub path: String,
    #[cfg(unix)]
    pub branch: Option<String>,
    #[cfg(unix)]
    pub base: Option<String>,
    pub source: Option<String>,
    pub version: String,
    pub cleanup_target: Option<String>,
}

pub(super) async fn select(
    pool: &Pool,
    kind: Kind,
    id: Uuid,
    target_column: &str,
) -> Result<Option<Selected>, WriteError> {
    let table = kind.table();
    let column = kind.path_column();
    let conn = pool.get().await.map_err(TransactionError::from)?;
    let row = conn
        .query_opt(
            &format!(
                "SELECT w.project_id,w.machine_id,m.owner_user_id,w.{column},w.branch_name,
                        w.base_branch,pc.root_path,w.xmin::text,{target_column}
                 FROM {table} w JOIN machines m ON m.id=w.machine_id
                 LEFT JOIN project_checkouts pc ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                 WHERE w.id=$1"
            ),
            &[&id],
        )
        .await
        .map_err(TransactionError::from)?;
    Ok(row.map(|row| Selected {
        project: row.get(0),
        machine: row.get(1),
        owner: row.get(2),
        path: row.get(3),
        #[cfg(unix)]
        branch: row.get(4),
        #[cfg(unix)]
        base: row.get(5),
        source: row.get(6),
        version: row.get(7),
        cleanup_target: row.get(8),
    }))
}

pub(crate) async fn try_key(
    tx: &Transaction<'_>,
    machine: Uuid,
    path: &str,
) -> Result<bool, WriteError> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Ok(false);
    }
    let root = tokio::task::spawn_blocking(move || resolve_user_path(&path))
        .await
        .map_err(DomainError::internal)?;
    let key = Key::new(machine, &root).map_err(DomainError::internal)?;
    match key.try_acquire(tx).await {
        Ok(()) => Ok(true),
        Err(CheckoutError::Busy | CheckoutError::Stale) => Ok(false),
        Err(CheckoutError::Transaction(error)) => Err(error.into()),
    }
}

pub(super) fn require_current(pool: &Pool, capture: &FenceCapture) -> Result<(), WriteError> {
    if capture.is_armed_for(pool) && capture.is_current() && !capture.refused() {
        return Ok(());
    }
    capture.note_refused();
    Err(unavailable("checkout lease is no longer current").into())
}

pub(super) async fn restore_prior_status(
    pool: &Pool,
    table: &str,
    id: Uuid,
    prior: &str,
    reservation: &str,
    local_path: Option<(Uuid, &str)>,
) -> Result<bool, WriteError> {
    pool.transaction(None, async |tx| -> Result<_, WriteError> {
        if let Some((machine, path)) = local_path
            && !try_key(tx, machine, path).await?
        {
            return Err(unavailable("checkout reservation is busy").into());
        }
        let restored = tx
            .execute(
                &format!(
                    "UPDATE {table} SET status=$2, updated_at=now() \
             WHERE id=$1 AND status='deleting' AND xmin::text=$3"
                ),
                &[&id, &prior, &reservation],
            )
            .await?;
        Ok(restored == 1)
    })
    .await
}

pub(super) async fn index_root(
    kind: Kind,
    id: Uuid,
    root: &Path,
    remote: bool,
    recovery: bool,
) -> Option<PathBuf> {
    if !matches!(kind, Kind::Worktree) || !root.is_absolute() {
        return None;
    }
    if remote {
        return Some(root.to_path_buf());
    }
    match tokio::fs::canonicalize(root).await {
        Ok(canonical) if canonical == root => Some(canonical),
        Ok(_) => {
            tracing::warn!(worktree_id = %id, "Code index retirement requires a canonical checkout path");
            None
        }
        Err(error) if recovery && error.kind() == std::io::ErrorKind::NotFound => {
            Some(root.to_path_buf())
        }
        Err(_) => None,
    }
}

pub(super) fn outcome(kind: Kind, outcome: LocalRemoveOutcome) -> Option<Outcome> {
    match outcome {
        LocalRemoveOutcome::Removed => None,
        LocalRemoveOutcome::Refused {
            error,
            error_code,
            uncommitted_changes,
        } => {
            let mut reply = json!({"success": false, "error": error});
            if let Some(code) = error_code {
                reply["error_code"] = json!(code);
            }
            if uncommitted_changes {
                reply["uncommitted_changes"] = json!(true);
            }
            Some(Outcome::Refused(reply))
        }
        LocalRemoveOutcome::Incomplete {
            error,
            error_code,
            git_deleted,
        } => {
            if matches!(kind, Kind::Clone) && error_code == "clone_removal_incomplete" {
                return Some(Outcome::Incomplete(json!({
                    "success": false,
                    "error": format!("Failed to delete clone files: {error}")
                })));
            }
            let mut reply = json!({"success": false, "error": error, "error_code": error_code});
            let field =
                if matches!(kind, Kind::Clone) && error_code == "cargo_target_cleanup_failed" {
                    "files_deleted"
                } else {
                    "git_deleted"
                };
            reply[field] = json!(git_deleted);
            Some(Outcome::Incomplete(reply))
        }
    }
}

#[cfg(unix)]
pub(super) async fn witness(
    kind: Kind,
    selected: &Selected,
    options: &Options,
    direct: bool,
) -> Option<Witness> {
    let path = PathBuf::from(&selected.path);
    let source = PathBuf::from(selected.source.as_deref()?);
    let branch = selected.branch.clone();
    let base = if selected.cleanup_target.is_some() {
        selected.cleanup_target.clone()
    } else if options.force_delete_branch {
        None
    } else {
        options
            .merged_into
            .clone()
            .or_else(|| selected.base.clone())
    };
    let absent_target = options
        .merged_into
        .clone()
        .filter(|_| direct && !options.force && !options.force_delete_branch);
    tokio::task::spawn_blocking(move || {
        if path
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            if matches!(kind, Kind::Clone) {
                return Witness::observe_absent_clone(&path, &source);
            }
            if let (Some(branch), Some(target)) = (branch.as_deref(), absent_target.as_deref()) {
                return Witness::observe_absent_worktree(&path, &source, branch, target);
            }
        }
        Witness::observe(
            kind.admission_kind(),
            &path,
            &source,
            branch.as_deref(),
            base.as_deref(),
        )
    })
    .await
    .ok()?
    .ok()
}

#[cfg(unix)]
pub(super) async fn save(
    home: &Path,
    reservation: Reservation,
    epoch: i64,
    intent: ReceiptIntent,
    witness: Witness,
) -> Result<Receipt, WriteError> {
    let home = home.to_owned();
    let receipt = Receipt {
        reservation,
        epoch,
        intent,
        witness,
    };
    tokio::task::spawn_blocking(move || receipt.save(&home).map(|()| receipt))
        .await
        .map_err(DomainError::internal)?
        .map_err(|_| {
            WriteError(
                unavailable("checkout receipt could not be saved"),
                Some("receipt_write"),
            )
        })
}

#[cfg(unix)]
pub(super) async fn load_receipt(home: &Path, reservation: Reservation) -> Option<Receipt> {
    let home = home.to_owned();
    tokio::task::spawn_blocking(move || Receipt::load(&home, &reservation))
        .await
        .ok()?
        .ok()
}

#[cfg(unix)]
pub(super) async fn remove_receipt(home: &Path, receipt: Receipt) {
    let id = receipt.reservation.row;
    let home = home.to_owned();
    let result = tokio::task::spawn_blocking(move || receipt.remove_completed(&home)).await;
    if !matches!(result, Ok(Ok(()))) {
        tracing::warn!(checkout_id = %id, reason = "receipt_cleanup", "Checkout receipt cleanup deferred");
    }
}
