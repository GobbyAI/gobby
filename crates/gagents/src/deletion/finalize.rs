use std::path::Path;

use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{FenceCapture, Pool, Transaction},
};
use uuid::Uuid;

use super::{Kind, WriteError, local, unavailable};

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

/// Finish only the exact reservation whose external work returned success.
pub(super) async fn finish_reserved(
    pool: &Pool,
    checkout: RemovalIdentity<'_>,
    version: &str,
    authority: Option<&FenceCapture>,
    index_root: Option<&str>,
    retain: bool,
) -> Result<Option<u64>, WriteError> {
    pool.transaction(None, async |tx| {
        if let Some(authority) = authority {
            local::require_current(pool, authority)?;
            if !local::try_key(tx, checkout.machine, checkout.path).await? {
                return Err(unavailable("checkout reservation is busy").into());
            }
        }
        let table = checkout.kind.table();
        let path_column = checkout.kind.path_column();
        let reserved = tx
            .query_opt(
                &format!(
                    "SELECT 1 FROM {table} WHERE id=$1 AND status='deleting'
                     AND xmin::text=$2 AND project_id=$3 AND machine_id=$4
                     AND {path_column}=$5 FOR UPDATE"
                ),
                &[
                    &checkout.id,
                    &version,
                    &checkout.project,
                    &checkout.machine,
                    &checkout.path,
                ],
            )
            .await
            .map_err(WriteError::row_statement)?;
        if reserved.is_none() {
            return Ok(None);
        }
        if let Some(authority) = authority {
            local::require_current(pool, authority)?;
        }
        if retain {
            tx.execute(
                &format!("UPDATE {table} SET status='abandoned', updated_at=now() WHERE id=$1"),
                &[&checkout.id],
            )
            .await
            .map_err(WriteError::row_statement)?;
            return Ok(Some(0));
        }
        finalize_removed(tx, checkout, index_root, Finalization::Reserved)
            .await
            .map(Some)
    })
    .await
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
    let clear_artifacts = match kind {
        Kind::Worktree => {
            "UPDATE task_artifacts
             SET worktree_id=CASE WHEN worktree_id=$1 THEN NULL ELSE worktree_id END,
                 worktree_path=CASE WHEN worktree_id=$1 THEN NULL ELSE worktree_path END,
                 base_commit_sha=CASE WHEN worktree_id=$1 AND clone_path IS NULL
                                      THEN NULL ELSE base_commit_sha END,
                 integration_workspace_id=CASE WHEN integration_workspace_id=$1
                                                THEN NULL ELSE integration_workspace_id END,
                 integration_branch=CASE WHEN integration_workspace_id=$1
                                          THEN NULL ELSE integration_branch END
             WHERE worktree_id=$1 OR integration_workspace_id=$1"
        }
        Kind::Clone => {
            "UPDATE task_artifacts
             SET clone_id=NULL, clone_path=NULL,
                 base_commit_sha=CASE WHEN worktree_path IS NULL THEN NULL ELSE base_commit_sha END
             WHERE clone_id=$1"
        }
    };
    let artifacts = tx
        .execute(clear_artifacts, &[&id])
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
        Finalization::Hourly => {
            format!("DELETE FROM {table} WHERE id=$1 AND status IS DISTINCT FROM 'deleting'")
        }
    };
    tx.execute(&delete, &[&id])
        .await
        .map_err(WriteError::row_statement)?;
    Ok(artifacts)
}
