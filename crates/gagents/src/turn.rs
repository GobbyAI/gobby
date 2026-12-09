//! In-process turn lifecycle reducer contract (D73).

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
pub use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnSnapshot {
    pub generation: i64,
    pub provider_turn_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cursor {
    Text(String),
    Offset(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnEvidence {
    pub source: String,
    pub generation: Option<i64>,
    pub provider_turn_key: Option<String>,
    pub request_id: Option<String>,
    pub cursor: Option<Cursor>,
    pub event_time: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransitionReason {
    StaleGeneration,
    StaleProviderTurn,
    SessionNotFound,
    ProviderError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnTransition {
    pub applied: bool,
    pub session_id: Uuid,
    pub generation: i64,
    pub status: Option<String>,
    pub reason: Option<TransitionReason>,
    pub queued_prompt_adopted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnError {
    SeamUnavailable,
    InvalidToken,
    Storage(String),
}

/// Turn mutations own their transaction; callers own processor execution.
/// Stale or missing sessions return unapplied transitions, not errors.
pub trait TurnReducer: Send + Sync {
    fn current(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>>;

    fn end_turn(
        &self,
        session_id: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>>;

    fn enter_wait<'a>(
        &'a self,
        session_id: Uuid,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>>;

    fn resolve_wait<'a>(
        &'a self,
        session_id: Uuid,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>>;
}
