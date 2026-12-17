//! Admitted inputs and output scopes for fresh agent workspace preparation.

use std::path::PathBuf;

use uuid::Uuid;

use super::definition_binding::DefinitionBindingRequest;

/// Scope and capabilities resolved by spawn admission, never from saved grants.
pub struct SpawnWorkspaceRequest<'a> {
    pub binding: &'a DefinitionBindingRequest,
    pub local_machine_id: Uuid,
    pub allow_external_checkout: bool,
    pub read_all_workspaces: bool,
    pub allow_managed_binaries: bool,
    /// Existing policy write paths, resolved to absolute paths by the caller.
    pub extra_write_paths: &'a [PathBuf],
}

/// Session workspace scope and the effective sandbox write exceptions.
#[derive(Debug, PartialEq, Eq)]
pub struct SpawnWorkspaceGrants {
    pub reads: Vec<PathBuf>,
    pub writes: Vec<PathBuf>,
    pub extra_write_paths: Vec<PathBuf>,
}

/// A child admitted on this machine and its currently assigned worktree, if any.
pub struct LocalSpawnWorkspace {
    pub checkout: Option<PathBuf>,
}

/// Resolve only the admitted child and its current run's registered task checkout.
/// A cwd, prior run, clone, or task claim alone carries no checkout authority.
pub async fn local_spawn_workspace(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    request: &SpawnWorkspaceRequest<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<LocalSpawnWorkspace>, gobby_core::postgres_pool::TransactionError> {
    let row = tx
        .query_opt(
            "SELECT w.worktree_path FROM sessions s
             LEFT JOIN agent_runs r ON r.id = s.agent_run_id AND r.child_session_id = s.id
                  AND r.machine_id = s.machine_id
             LEFT JOIN worktrees w ON w.id = r.worktree_id AND w.machine_id = s.machine_id
                  AND w.project_id = s.project_id AND w.workspace_role = 'task'
                  AND w.status = 'active' AND w.task_id IS NOT NULL
                  AND (r.task_id IS NULL OR r.task_id = w.task_id)
             WHERE s.id = $1 AND s.project_id = $2 AND s.machine_id = $3 AND s.seq_num = $4
             FOR SHARE OF s",
            &[
                &session,
                &project,
                &request.local_machine_id,
                &request.binding.seq_num,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(LocalSpawnWorkspace {
        checkout: row.try_get::<_, Option<String>>(0)?.map(PathBuf::from),
    }))
}
