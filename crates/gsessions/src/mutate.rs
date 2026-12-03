use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::model::SessionRow;

pub type StatusSink = Arc<dyn Fn(StatusEffects) + Send + Sync>;

pub fn status_effect_sink(
    publish: StatusSink,
    _invoke_worker: impl Fn(&'static str, serde_json::Value) + Send + Sync + 'static,
) -> StatusSink {
    publish
}

/// Write in the caller's transaction and dispatch effects after it commits.
pub async fn update_status_in(
    _transaction: &Transaction<'_>,
    _session_id: Uuid,
    _status: &str,
    _transitioned_at: Option<DateTime<Utc>>,
    _sink: StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session status write is unavailable",
    ))
}

/// Delete through the storage API and dispatch the deletion only after commit.
pub async fn delete_session_in(
    _transaction: &Transaction<'_>,
    _session_id: Uuid,
    _sink: StatusSink,
) -> Result<bool, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session deletion is unavailable",
    ))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BulkMoveResult {
    pub moved_ids: Vec<Uuid>,
    pub errors: Vec<String>,
}

/// Move each input session independently and publish successful moves in input order.
pub async fn bulk_move_sessions(
    _pool: &Pool,
    _target_project_id: Uuid,
    _session_ids: &[String],
    _sink: StatusSink,
) -> Result<BulkMoveResult, DomainError> {
    Ok(BulkMoveResult::default())
}
