//! Dormant Sessions owner reads over the serve pool, pending handoff to MEM-1 and PIPE-1/2.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::{MemoryRead, PipelinesRead, ProjectScope};
use uuid::Uuid;

pub struct PoolMemoryRead(pub Arc<Pool>);

impl MemoryRead for PoolMemoryRead {
    fn memories_created(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
}

pub struct PoolPipelinesRead(pub Arc<Pool>);

impl PipelinesRead for PoolPipelinesRead {
    fn active_execution_sessions<'a>(
        &'a self,
        _session_ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<Uuid>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
