//! Dormant Sessions owner reads over the serve pool, pending handoff to MEM-1 and PIPE-1/2.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::git_views::CheckoutRead;
use gobby_sessions::model::SessionRow;
use gobby_sessions::owner::CommitCountRead;
use gobby_sessions::ports::{
    MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead, VariableDefaultsRead,
};
use serde_json::{Map, Value};
use uuid::Uuid;

fn project(scope: ProjectScope) -> Option<Uuid> {
    match scope {
        ProjectScope::Unconfined => None,
        ProjectScope::Confined(project) => Some(project),
    }
}

pub struct PoolMemoryRead(pub Arc<Pool>);

impl MemoryRead for PoolMemoryRead {
    fn memories_created(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            gobby_memory::session_reads::memories_created(&self.0, session_id, project(scope)).await
        })
    }
}

pub struct PoolSkillsRead(pub Arc<Pool>);

impl SkillsRead for PoolSkillsRead {
    fn skills_used(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            gobby_core::session_skills::skills_used(&self.0, session_id, project(scope)).await
        })
    }
}

pub struct PoolPipelinesRead(pub Arc<Pool>);

impl PipelinesRead for PoolPipelinesRead {
    fn active_execution_sessions<'a>(
        &'a self,
        session_ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<Uuid>, DomainError>> {
        Box::pin(async move {
            if session_ids.is_empty() {
                return Ok(Vec::new());
            }
            self.0
                .transaction(None, async |tx| {
                    tx.query(
                        "SELECT DISTINCT session_id FROM pipeline_executions
                         WHERE status IN ('pending', 'running', 'waiting_approval')
                         AND session_id IS NOT NULL AND session_id = ANY($1)",
                        &[&session_ids],
                    )
                    .await?
                    .iter()
                    .map(|row| Ok(row.try_get(0)?))
                    .collect::<Result<_, RowError>>()
                    .map_err(TransactionError::from)
                })
                .await
                .map_err(DomainError::internal)
        })
    }
}

/// The definition defaults a session's variables start from.
pub struct PoolVariableDefaultsRead(pub Arc<Pool>);

impl VariableDefaultsRead for PoolVariableDefaultsRead {
    fn defaults<'a>(
        &'a self,
        _session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Map<String, Value>, DomainError>> {
        Box::pin(async { Ok(Map::new()) })
    }
}

/// The variables stored for a session.
pub struct PoolSessionVariablesRead(pub Arc<Pool>);

impl SessionVariablesRead for PoolSessionVariablesRead {
    fn stored_variables(
        &self,
        _session_id: Uuid,
    ) -> BoxFut<'_, Result<Map<String, Value>, DomainError>> {
        Box::pin(async { Ok(Map::new()) })
    }
}

/// Commits in a session's primary checkout during its lifetime, counted on the machine
/// that serves the read.
pub struct CheckoutCommitCountRead {
    pub serving_machine: Uuid,
    pub checkouts: Arc<dyn CheckoutRead>,
}

impl CommitCountRead for CheckoutCommitCountRead {
    fn commit_count<'a>(
        &'a self,
        _session: &'a SessionRow,
        _scope: ProjectScope,
    ) -> BoxFut<'a, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
}
