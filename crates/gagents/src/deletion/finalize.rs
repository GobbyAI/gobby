use std::path::{Path, PathBuf};

use gobby_core::{domain_error::DomainError, postgres_pool::Transaction};
use serde_json::json;
use uuid::Uuid;

use super::{Kind, Outcome, WriteError};
use crate::effects::{LocalRemoveOutcome, LocalWorkspaceRemove, PreparedLocalRemoval};

#[derive(Clone, Copy)]
pub(crate) struct RemovalIdentity<'a> {
    pub kind: Kind,
    pub id: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub path: &'a str,
}

pub(crate) enum Finalization {
    Reserved,
    Hourly,
}

pub(super) async fn retirement_root(
    kind: Kind,
    id: Uuid,
    path: &str,
    remote: bool,
    recovery: bool,
) -> Option<PathBuf> {
    if !matches!(kind, Kind::Worktree) {
        return None;
    }
    let root = Path::new(path);
    if remote {
        return root.is_absolute().then(|| root.to_path_buf());
    }
    match tokio::fs::canonicalize(root).await {
        Ok(canonical) if root.is_absolute() && canonical.as_os_str() == root.as_os_str() => {
            Some(canonical)
        }
        Ok(_) => {
            tracing::warn!(
                target: "gobby",
                worktree_id = %id,
                "Skipping code index selector retirement because the canonical path differs from the registered path"
            );
            None
        }
        Err(error) if recovery && error.kind() == std::io::ErrorKind::NotFound => {
            root.is_absolute().then(|| root.to_path_buf())
        }
        Err(_) => None,
    }
}

pub(super) async fn finish_local_expiry(
    tx: &Transaction<'_>,
    checkout: RemovalIdentity<'_>,
    request: LocalWorkspaceRemove,
    remove: PreparedLocalRemoval,
) -> Result<Outcome, WriteError> {
    let branch = request.branch_name.clone();
    Ok(match remove(request).await {
        LocalRemoveOutcome::Removed => {
            let artifacts =
                finalize_removed(tx, checkout, Some(checkout.path), Finalization::Hourly).await?;
            Outcome::Removed {
                id: checkout.id,
                project: checkout.project,
                machine: checkout.machine,
                branch,
                path: checkout.path.to_owned(),
                artifacts,
                remote: false,
            }
        }
        LocalRemoveOutcome::Refused {
            error,
            error_code,
            uncommitted_changes,
        } => Outcome::Refused(
            json!({"error": error, "error_code": error_code, "uncommitted_changes": uncommitted_changes}),
        ),
        LocalRemoveOutcome::Incomplete {
            error,
            error_code,
            git_deleted,
        } => Outcome::Incomplete(
            json!({"error": error, "error_code": error_code, "git_deleted": git_deleted}),
        ),
    })
}

/// Finalize a removal while the caller holds the matching checkout row lock.
pub(crate) async fn finalize_removed(
    tx: &Transaction<'_>,
    checkout: RemovalIdentity<'_>,
    index_root: Option<&str>,
    finalization: Finalization,
) -> Result<u64, WriteError> {
    let RemovalIdentity {
        kind,
        id,
        project,
        machine,
        path,
    } = checkout;
    if let Some(root) = index_root.filter(|_| matches!(kind, Kind::Worktree)) {
        let overlay: Uuid = gobby_core::project::code_index_id_for_canonical_root(Path::new(root))
            .parse()
            .map_err(DomainError::internal)?;
        tx.execute(
            "DELETE FROM code_indexed_project_states s
             WHERE s.machine_id=$1 AND s.project_id=$2 AND s.root_path=$3 AND s.project_id<>$4
             AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.id=s.project_id)",
            &[&machine, &overlay, &root, &project],
        )
        .await
        .map_err(WriteError::row_statement)?;
    }
    let artifact = format!("{}_id", kind.name());
    let column = kind.path_column();
    let other_column = match kind {
        Kind::Worktree => Kind::Clone.path_column(),
        Kind::Clone => Kind::Worktree.path_column(),
    };
    let artifacts = tx
        .execute(
            &format!(
                "UPDATE task_artifacts
                 SET {artifact}=NULL, {column}=NULL,
                     base_commit_sha=CASE WHEN {other_column} IS NULL THEN NULL ELSE base_commit_sha END
                 WHERE {artifact}=$1"
            ),
            &[&id],
        )
        .await
        .map_err(WriteError::row_statement)?;
    tx.execute(
        "UPDATE sessions SET workspace_path=NULL, workspace_generation=workspace_generation+1
         WHERE project_id=$1 AND machine_id=$2 AND workspace_path=$3",
        &[&project, &machine, &path],
    )
    .await
    .map_err(WriteError::row_statement)?;
    let table = kind.table();
    let delete = match finalization {
        Finalization::Reserved => format!("DELETE FROM {table} WHERE id=$1 AND status='deleting'"),
        Finalization::Hourly => format!("DELETE FROM {table} WHERE id=$1"),
    };
    tx.execute(&delete, &[&id])
        .await
        .map_err(WriteError::row_statement)?;
    Ok(artifacts)
}
