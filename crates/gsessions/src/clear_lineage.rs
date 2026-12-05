//! Owner interface for fresh-session retirement.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::model::SessionRow;
use crate::mutate::StatusSink;

/// Releases a still-open claim through the tasks owner.
pub trait ClearSuccessorClaims: Send + Sync {
    fn release_if_owned(
        &self,
        task_id: Uuid,
        predecessor_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>>;
}

pub async fn bind_native_clear_successor(
    _pool: &Pool,
    _successor_id: Uuid,
    _claims: &dyn ClearSuccessorClaims,
    _status: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    Err(unavailable())
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Clear lineage is unavailable",
    )
}
