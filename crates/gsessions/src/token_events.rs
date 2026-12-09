//! Session token-event reads.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

/// An in-process request clock override for deterministic ingestion-time reads.
/// The HTTP client cannot set this extension.
#[derive(Clone, Copy)]
pub struct TokenEventClock(pub DateTime<Utc>);

/// The owner read is deliberately unavailable until the artifact implementation.
pub async fn list_session_events(
    _pool: &Pool,
    _session_id: Uuid,
    _limit: i64,
    _since: Option<&str>,
    _now: DateTime<Utc>,
) -> Result<Vec<Value>, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session token events unavailable",
    ))
}
