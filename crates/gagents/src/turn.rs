//! In-process turn lifecycle reducer contract (D73).

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
pub use gobby_workflows::event::ProtocolCursor as Cursor;
pub use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnSnapshot {
    pub generation: i64,
    pub provider_turn_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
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
    SessionTerminal,
    Duplicate,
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

pub async fn begin_turn(
    _pool: &Pool,
    session_id: Uuid,
    _evidence: TurnEvidence,
    _status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    Ok(TurnTransition {
        applied: false,
        session_id,
        generation: 0,
        status: None,
        reason: Some(TransitionReason::SessionNotFound),
        queued_prompt_adopted: false,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_core::json::Json;
    use gobby_workflows::event::ProtocolCursor;

    fn assert_cursor_kept(raw: Json) {
        let expected = ProtocolCursor::try_from(&raw).unwrap();
        let cursor = Cursor::try_from(&raw);
        assert!(
            cursor.is_ok(),
            "canonical cursor {raw:?} must be representable"
        );
        let evidence = TurnEvidence {
            source: "fixture".into(),
            generation: Some(1),
            provider_turn_key: None,
            request_id: None,
            cursor: Some(cursor.unwrap()),
            event_time: DateTime::from_timestamp(0, 0).unwrap(),
        };
        assert_eq!(evidence.cursor.as_ref().unwrap(), &expected);
    }

    #[test]
    fn turn_evidence_keeps_true_cursor() {
        assert_cursor_kept(Json::Bool(true));
    }

    #[test]
    fn turn_evidence_keeps_false_cursor() {
        assert_cursor_kept(Json::Bool(false));
    }

    #[test]
    fn turn_evidence_keeps_negative_cursor() {
        assert_cursor_kept(Json::Int("-71".into()));
    }

    #[test]
    fn turn_evidence_keeps_integer_above_u64_cursor() {
        assert_cursor_kept(Json::Int("18446744073709551633".into()));
    }

    #[test]
    fn turn_evidence_keeps_opaque_text_cursor() {
        assert_cursor_kept(Json::Str("opaque cursor".into()));
    }
}
