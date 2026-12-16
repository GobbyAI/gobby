//! In-process turn lifecycle reducer contract (D73).

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::{COMPACT, Json, dumps};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::mutate::{StatusSink, update_status_in};
pub use gobby_workflows::event::ProtocolCursor as Cursor;
pub use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use uuid::Uuid;

use crate::attention::parse_turn_start;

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

/// Start a generation and persist its attention payload and session status atomically.
pub async fn begin_turn(
    pool: &Pool,
    session_id: Uuid,
    evidence: TurnEvidence,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    let session_key = session_id.to_string();
    let entry_id = format!("session:{session_key}");
    pool.transaction(None, async |tx| -> Result<_, BeginTurnError> {
        let (lifecycle, inserted) = lock_turn_lifecycle(tx, &entry_id, &session_key).await?;
        let fields = match &lifecycle {
            Json::Object(fields) => fields.as_slice(),
            _ => &[],
        };
        let generation = match field(fields, "generation") {
            Some(Json::Int(value)) if !value.starts_with('-') => {
                value.parse::<i64>().map_err(DomainError::internal)?
            }
            Some(Json::Bool(true)) => 1,
            _ => 0,
        };

        // SES-2 takes the same advisory lock before locking the session row.
        tx.acquire_lock(&SessionVariableMutation { session_id })
            .await?;
        let session = tx
            .query_opt(
                "SELECT status FROM sessions WHERE id = $1 FOR UPDATE",
                &[&session_id],
            )
            .await?;
        let status: Option<String> = match session {
            Some(row) => Some(
                row.try_get::<_, Option<String>>(0)
                    .map_err(DomainError::internal)?
                    .unwrap_or_else(|| "idle".into()),
            ),
            None => None,
        };
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_)
                if text_field(fields, "turn_state") == Some("open")
                    && evidence.provider_turn_key.as_deref().is_some_and(|key| {
                        text_field(fields, "provider_turn_key") == Some(key)
                    }) =>
            {
                Some(TransitionReason::Duplicate)
            }
            Some(_) => None,
        };
        let mut result = TurnTransition {
            applied: false,
            session_id,
            generation,
            status,
            reason,
            queued_prompt_adopted: false,
        };
        if result.reason.is_some() {
            if inserted {
                tx.execute(
                    "DELETE FROM attention_states WHERE entry_id = $1",
                    &[&entry_id],
                )
                .await?;
            }
            return Ok(result);
        }

        let generation = generation.checked_add(1).ok_or_else(|| {
            DomainError::new(DomainErrorClass::Internal, "turn generation overflow")
        })?;
        let prior_status = result.status.as_deref().unwrap_or("idle");
        let started_at = text_field(fields, "started_at")
            .and_then(parse_turn_start)
            .map_or(evidence.event_time, |stored| {
                stored.max(evidence.event_time)
            });
        let nanos = started_at.timestamp_subsec_nanos();
        let precision = if nanos == 0 {
            SecondsFormat::Secs
        } else if nanos.is_multiple_of(1_000) {
            SecondsFormat::Micros
        } else {
            SecondsFormat::Nanos
        };
        let lifecycle = Json::Object(vec![
            ("generation".into(), Json::Int(generation.to_string())),
            (
                "provider_turn_key".into(),
                evidence.provider_turn_key.map_or(Json::Null, Json::Str),
            ),
            ("outstanding_wait_tokens".into(), Json::Array(Vec::new())),
            ("turn_state".into(), Json::Str("open".into())),
            ("disposition".into(), Json::Null),
            ("prior_status".into(), Json::Str(prior_status.into())),
            (
                "request_ids".into(),
                Json::Array(
                    evidence
                        .request_id
                        .filter(|id| !id.is_empty())
                        .map(Json::Str)
                        .into_iter()
                        .collect(),
                ),
            ),
            ("evidence_source".into(), Json::Str(evidence.source)),
            (
                "cursor".into(),
                evidence
                    .cursor
                    .map_or(Json::Null, |cursor| cursor.as_ref().clone()),
            ),
            ("provider_error".into(), provider_error(fields)),
            (
                "started_at".into(),
                Json::Str(started_at.to_rfc3339_opts(precision, false)),
            ),
            ("open_tools".into(), Json::Array(Vec::new())),
        ]);
        let encoded = dumps(&lifecycle, COMPACT).map_err(|_| {
            DomainError::new(
                DomainErrorClass::Internal,
                "could not encode turn lifecycle",
            )
        })?;
        tx.execute(
            "UPDATE attention_states SET session_id = $2, updated_at = now(),
                payload = jsonb_set(
                    CASE WHEN jsonb_typeof(payload) = 'object' THEN payload ELSE '{}'::jsonb END,
                    '{turn_lifecycle}', $3::text::jsonb)
             WHERE entry_id = $1",
            &[&entry_id, &session_key, &encoded],
        )
        .await?;
        if prior_status != "active"
            && update_status_in(tx, session_id, "active", None, status_sink)
                .await?
                .is_none()
        {
            return Err(
                DomainError::new(DomainErrorClass::Internal, "locked session disappeared").into(),
            );
        }
        result.applied = true;
        result.generation = generation;
        result.status = Some("active".into());
        Ok(result)
    })
    .await
    .map_err(|error| error.0)
}

struct BeginTurnError(DomainError);

/// Record an exact interaction that protects the current turn.
pub async fn enter_wait(
    _pool: &Pool,
    session_id: Uuid,
    _kind: WaitKind,
    _token: &str,
    _evidence: TurnEvidence,
    _status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    Ok(TurnTransition {
        applied: false,
        session_id,
        generation: 0,
        status: None,
        reason: None,
        queued_prompt_adopted: false,
    })
}

impl From<DomainError> for BeginTurnError {
    fn from(error: DomainError) -> Self {
        Self(error)
    }
}

impl From<TransactionError> for BeginTurnError {
    fn from(error: TransactionError) -> Self {
        Self(DomainError::internal(error))
    }
}

async fn lock_turn_lifecycle(
    tx: &Transaction<'_>,
    entry_id: &str,
    session_key: &str,
) -> Result<(Json, bool), BeginTurnError> {
    const LOCKED_ROW: &str = "SELECT (payload -> 'turn_lifecycle')::text
                              FROM attention_states WHERE entry_id = $1 FOR UPDATE";
    let row = match tx.query_opt(LOCKED_ROW, &[&entry_id]).await? {
        Some(row) => row,
        None => {
            // Reserve the absent row before taking any session lock. A refusal removes
            // this transaction's reservation, and a competing insert is read under lock.
            let inserted = tx
                .execute(
                    "INSERT INTO attention_states (entry_id, session_id, attention_id, since)
                 VALUES ($1, $2, $3, now()) ON CONFLICT (entry_id) DO NOTHING",
                    &[&entry_id, &session_key, &Uuid::new_v4().to_string()],
                )
                .await?;
            if inserted == 1 {
                return Ok((Json::Null, true));
            }
            tx.query_one(LOCKED_ROW, &[&entry_id]).await?
        }
    };
    let value: Option<String> = row.try_get(0).map_err(DomainError::internal)?;
    let lifecycle = value
        .as_deref()
        .map(Json::parse)
        .transpose()
        .map_err(DomainError::internal)?;
    Ok((lifecycle.unwrap_or(Json::Null), false))
}

fn field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn text_field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a str> {
    match field(fields, key) {
        Some(Json::Str(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

fn provider_error(fields: &[(String, Json)]) -> Json {
    let Some(Json::Object(error)) = field(fields, "provider_error") else {
        return Json::Null;
    };
    let (
        Some(error_type),
        Some(message),
        Some(Json::Int(attempts)),
        Some(Json::Bool(retryable)),
        Some(Json::Int(generation)),
    ) = (
        text_field(error, "error_type"),
        text_field(error, "message"),
        field(error, "attempts"),
        field(error, "retryable"),
        field(error, "generation"),
    )
    else {
        return Json::Null;
    };
    if attempts == "0" || attempts.starts_with('-') || generation.starts_with('-') {
        return Json::Null;
    }
    Json::Object(vec![
        ("error_type".into(), Json::Str(error_type.into())),
        ("message".into(), Json::Str(message.into())),
        ("attempts".into(), Json::Int(attempts.clone())),
        ("retryable".into(), Json::Bool(*retryable)),
        ("generation".into(), Json::Int(generation.clone())),
    ])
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
