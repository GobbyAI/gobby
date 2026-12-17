//! Storage boundary for ownership of a staged compact attempt.

use chrono::{DateTime, Utc};
use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum ClaimSite {
    AfterTool,
    Stop,
}

pub struct DeliveryClaim {
    pub session_id: Uuid,
    pub handoff_id: Uuid,
    pub attempt_id: String,
    pub dispatch_owner: Uuid,
    pub dispatch_started_at: DateTime<Utc>,
    pub reclaimed_dispatch_started_at: Option<DateTime<Utc>>,
}

pub async fn claim_staged_compact(
    _pool: &Pool,
    _session_id: Uuid,
    _attempt_id: &str,
    _dispatch_owner: Uuid,
    _site: ClaimSite,
) -> Result<Option<DeliveryClaim>, DomainError> {
    Ok(None)
}

pub async fn receipt_staged_compact(
    _pool: &Pool,
    _claim: &DeliveryClaim,
    _continuation_session_id: Uuid,
) -> Result<bool, DomainError> {
    Ok(false)
}
