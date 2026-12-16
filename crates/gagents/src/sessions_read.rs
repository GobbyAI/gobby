//! Dormant Sessions owner reads of agent runs and worktrees
//! (`gobby_sessions::ports::AgentsRead`) over the serve pool.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::{AgentsRead, ProjectScope, Worktree};
use uuid::Uuid;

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
            let _ = (&self.pool, session_ids);
            Ok(Vec::new())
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
        Box::pin(async move {
            let _ = (&self.pool, self.machine_id, session_ids, scope);
            Ok(BTreeMap::new())
        })
    }
}
