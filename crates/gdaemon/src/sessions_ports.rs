//! Dormant Sessions owner reads over the serve pool, pending handoff to MEM-1 and PIPE-1/2.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::{MemoryRead, PipelinesRead, ProjectScope};
use uuid::Uuid;

pub struct PoolMemoryRead(pub Arc<Pool>);

impl MemoryRead for PoolMemoryRead {
    fn memories_created(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            let project = match scope {
                ProjectScope::Unconfined => None,
                ProjectScope::Confined(project) => Some(project),
            };
            self.0
                .transaction(None, async |tx| {
                    let row = tx
                        .query_one(
                            "SELECT COUNT(*) FROM memories WHERE source_session_id = $1
                             AND ($2::uuid IS NULL OR project_id = $2)",
                            &[&session_id, &project],
                        )
                        .await?;
                    row.try_get(0).map_err(TransactionError::from)
                })
                .await
                .map_err(DomainError::internal)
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
