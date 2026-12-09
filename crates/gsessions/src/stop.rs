//! Persistence for the Sessions stop signal.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub struct StopSignal {
    pub session_id: Uuid,
    pub source: String,
    pub reason: Option<String>,
    pub requested_at: DateTime<Utc>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

pub async fn signal_stop(
    _pool: &Pool,
    _session_id: &str,
    _source: &str,
    _reason: Option<&str>,
    _now: DateTime<Utc>,
) -> Result<StopSignal, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Stop signal storage is not implemented",
    ))
}

pub async fn get_signal(
    _pool: &Pool,
    _session_id: &str,
) -> Result<Option<StopSignal>, DomainError> {
    Ok(None)
}

pub async fn acknowledge(
    _pool: &Pool,
    _session_id: &str,
    _now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    Ok(false)
}

pub async fn clear(_pool: &Pool, _session_id: &str) -> Result<bool, DomainError> {
    Ok(false)
}
