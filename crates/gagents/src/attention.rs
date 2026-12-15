//! Native attention storage and event ordering. Dormant until activation.

use std::time::Instant;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub struct AttentionState {
    pub entry_id: String,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub attention_id: String,
    pub state: Option<String>,
    pub reason: Option<String>,
    pub kind: Option<String>,
    pub fingerprint: Option<String>,
    pub payload: Value,
    pub since: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct AttentionTransition<'a> {
    pub entry_id: &'a str,
    pub run_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub state: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub payload: Option<&'a Value>,
    pub expected_attention_id: Option<&'a str>,
    pub expected_fingerprint: Option<&'a str>,
    pub expected_payload: Option<&'a Value>,
    pub mark_seen: bool,
}

#[derive(Debug, PartialEq)]
pub struct AttentionTransitionResult {
    pub applied: bool,
    pub current: Option<AttentionState>,
}

#[derive(Debug)]
pub struct AttentionSnapshot {
    pub epoch: Uuid,
    pub seq: u64,
    pub states: Vec<AttentionState>,
}

pub struct AttentionStore;

impl AttentionStore {
    pub fn new(
        _pool: Pool,
        _clock: impl Fn() -> (DateTime<Utc>, Instant) + Send + Sync + 'static,
        _publish: impl Fn(Value) -> BoxFut<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        Self
    }

    pub async fn transition(
        &self,
        _request: AttentionTransition<'_>,
    ) -> Result<AttentionTransitionResult, DomainError> {
        Ok(AttentionTransitionResult {
            applied: false,
            current: None,
        })
    }

    pub async fn snapshot(&self) -> Result<AttentionSnapshot, DomainError> {
        Ok(AttentionSnapshot {
            epoch: Uuid::nil(),
            seq: 0,
            states: Vec::new(),
        })
    }
}
