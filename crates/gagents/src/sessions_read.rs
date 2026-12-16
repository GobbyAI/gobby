//! Dormant Sessions owner reads of agent runs and worktrees
//! (`gobby_sessions::ports::AgentsRead`) over the serve pool.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::{AgentsRead, ProjectScope, Worktree};
use uuid::Uuid;

use crate::session_port::containing_worktree_id;

/// Python's active run read (`routes/sessions/core.py:172-181`), narrowed to the requested
/// sessions.
const ACTIVE_RUN_SESSIONS: &str = "SELECT DISTINCT parent_session_id FROM agent_runs
     WHERE status IN ('pending', 'running') AND parent_session_id = ANY($1)";

/// The requested sessions that can hold a worktree here (`core.py:42-75`): this machine's,
/// with a recorded workspace, in the caller's project when it is confined.
const LOCAL_WORKSPACES: &str = "SELECT id, project_id, workspace_path FROM sessions
     WHERE id = ANY($1) AND machine_id = $2 AND ($3::uuid IS NULL OR project_id = $3)
       AND workspace_path IS NOT NULL AND workspace_path <> ''";

/// Re-read on this machine only; a row is kept only while it is in its session's project,
/// so an ownership change between the two reads cannot leave the resolved scope.
const WORKTREE_ROWS: &str = "SELECT id, project_id, machine_id, worktree_path FROM worktrees
     WHERE id = ANY($1) AND machine_id = $2";

/// Reads for the Sessions list and detail routes, on the machine `machine_id` serves.
pub struct PoolAgentsRead {
    pool: Arc<Pool>,
    machine_id: Uuid,
}

impl PoolAgentsRead {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self { pool, machine_id }
    }
}

impl AgentsRead for PoolAgentsRead {
    fn active_run_sessions<'a>(
        &'a self,
        session_ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<Uuid>, DomainError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    tx.query(ACTIVE_RUN_SESSIONS, &[&session_ids])
                        .await?
                        .iter()
                        .map(|row| row.try_get(0).map_err(TransactionError::from))
                        .collect::<Result<Vec<Uuid>, TransactionError>>()
                })
                .await
                .map_err(DomainError::internal)
        })
    }

    /// No caller reads this; its trait method is being removed.
    fn session_run_parent(&self, _run_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async { Ok(None) })
    }

    fn session_worktrees<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, Worktree>, DomainError>> {
        let project = match scope {
            ProjectScope::Unconfined => None,
            ProjectScope::Confined(project) => Some(project),
        };
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    let sessions = tx
                        .query(
                            LOCAL_WORKSPACES,
                            &[&session_ids, &self.machine_id, &project],
                        )
                        .await?;
                    let mut held = Vec::new();
                    for row in &sessions {
                        let session: Uuid = row.try_get(0)?;
                        let project_id: Uuid = row.try_get(1)?;
                        let workspace: String = row.try_get(2)?;
                        if let Some(worktree) =
                            containing_worktree_id(tx, self.machine_id, project_id, &workspace)
                                .await?
                        {
                            held.push((session, project_id, worktree));
                        }
                    }
                    let ids: Vec<Uuid> = held.iter().map(|(_, _, worktree)| *worktree).collect();
                    let mut rows = HashMap::new();
                    for row in tx.query(WORKTREE_ROWS, &[&ids, &self.machine_id]).await? {
                        let id: Uuid = row.try_get(0)?;
                        let path: String = row.try_get(3)?;
                        rows.insert(id, (row.try_get(1)?, row.try_get(2)?, PathBuf::from(path)));
                    }
                    Ok::<_, TransactionError>(
                        held.into_iter()
                            .filter_map(|(session, resolved_project, id)| {
                                let (project_id, machine_id, path) = rows
                                    .get(&id)
                                    .filter(|(project_id, _, _)| *project_id == resolved_project)?
                                    .clone();
                                Some((
                                    session,
                                    Worktree {
                                        id,
                                        project_id,
                                        machine_id,
                                        path,
                                    },
                                ))
                            })
                            .collect(),
                    )
                })
                .await
                .map_err(DomainError::internal)
        })
    }
}
