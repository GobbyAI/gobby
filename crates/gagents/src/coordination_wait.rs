//! Dormant storage boundary for cross-session coordination waits.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub enum WaitCondition<'a> {
    Key(&'a str),
    Statuses(&'a [&'a str]),
    Reply,
    Background(&'a str),
}

#[derive(Clone, Copy, Debug)]
pub struct WaitRequest<'a> {
    pub waiter: Uuid,
    pub owner: Uuid,
    pub condition: WaitCondition<'a>,
    pub timeout_seconds: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Waiting,
    Released,
    Replied,
    StatusMatched,
    OwnerEnded,
    Cancelled,
    Timeout,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoordinationWait {
    pub id: String,
    pub outcome: WaitOutcome,
    pub expires_at: DateTime<Utc>,
    pub matched_status: Option<String>,
    pub message_id: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitError {
    InvalidCondition,
    InvalidTimeout,
    InvalidOwner,
    MissingOwner,
    MissingWaiter,
    NotOwned,
    Unavailable,
}

pub struct CoordinationWaits<'a>(pub &'a Pool);

impl CoordinationWaits<'_> {
    pub async fn register(&self, _request: WaitRequest<'_>) -> Result<CoordinationWait, WaitError> {
        Err(WaitError::Unavailable)
    }

    pub async fn refresh(
        &self,
        _id: &str,
        _waiter_machine: Uuid,
    ) -> Result<Option<CoordinationWait>, WaitError> {
        Err(WaitError::Unavailable)
    }

    pub async fn cancel(&self, _id: &str, _waiter: Uuid) -> Result<CoordinationWait, WaitError> {
        Err(WaitError::Unavailable)
    }
}
