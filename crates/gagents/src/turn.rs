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

pub mod end_turn;
pub mod provider_failure;
mod queued_prompt;
mod reducer;
mod replay;

use queued_prompt::QueuedPromptDecision;
pub use queued_prompt::QueuedPromptObservation;
pub use reducer::{DatabaseTurnReducer, current_turn};
pub use replay::KeylessBeginReplay;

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
    begin_turn_with_replay(pool, session_id, evidence, status_sink, None).await
}

/// Begin a turn for a detached delivery, using its original enqueue time for freshness.
pub async fn begin_replayed_turn(
    pool: &Pool,
    session_id: Uuid,
    evidence: TurnEvidence,
    status_sink: StatusSink,
    replay: KeylessBeginReplay,
) -> Result<TurnTransition, DomainError> {
    begin_turn_with_replay(pool, session_id, evidence, status_sink, Some(replay)).await
}

async fn begin_turn_with_replay(
    pool: &Pool,
    session_id: Uuid,
    evidence: TurnEvidence,
    status_sink: StatusSink,
    replay: Option<KeylessBeginReplay>,
) -> Result<TurnTransition, DomainError> {
    let session_key = session_id.to_string();
    let entry_id = format!("session:{session_key}");
    pool.transaction(None, async |tx| -> Result<_, TurnWriteError> {
        let (lifecycle, inserted) = lock_turn_lifecycle(tx, &entry_id, &session_key).await?;
        let fields = match &lifecycle {
            Json::Object(fields) => fields.as_slice(),
            _ => &[],
        };
        let generation = turn_generation(fields)?;
        let status = lock_session_status(tx, session_id).await?;
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_) if replay::duplicate_begin(fields, generation, &evidence, replay) => {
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
            discard_reservation(tx, &entry_id, inserted).await?;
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
            ("started_at".into(), Json::Str(turn_timestamp(started_at))),
            ("open_tools".into(), Json::Array(Vec::new())),
        ]);
        write_turn_lifecycle(tx, &entry_id, &session_key, &lifecycle).await?;
        write_turn_status(tx, session_id, prior_status, "active", status_sink).await?;
        result.applied = true;
        result.generation = generation;
        result.status = Some("active".into());
        Ok(result)
    })
    .await
    .map_err(|error| error.0)
}

/// Record an exact interaction that protects the current turn.
pub async fn enter_wait(
    pool: &Pool,
    session_id: Uuid,
    kind: WaitKind,
    token: &str,
    evidence: TurnEvidence,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    if token.is_empty() {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "wait token is required",
        ));
    }
    let session_key = session_id.to_string();
    let entry_id = format!("session:{session_key}");
    pool.transaction(None, async |tx| -> Result<_, TurnWriteError> {
        let (lifecycle, inserted) = lock_turn_lifecycle(tx, &entry_id, &session_key).await?;
        let mut fields = match lifecycle {
            Json::Object(fields) => fields,
            _ => Vec::new(),
        };
        let generation = turn_generation(&fields)?;
        let status = lock_session_status(tx, session_id).await?;
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_) if evidence.generation.is_some_and(|value| value != generation) => {
                Some(TransitionReason::StaleGeneration)
            }
            Some(_)
                if evidence
                    .provider_turn_key
                    .as_deref()
                    .zip(text_field(&fields, "provider_turn_key"))
                    .is_some_and(|(incoming, stored)| incoming != stored) =>
            {
                Some(TransitionReason::StaleProviderTurn)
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
        let Some(prior_status) = result.status.as_deref().filter(|_| result.reason.is_none())
        else {
            discard_reservation(tx, &entry_id, inserted).await?;
            return Ok(result);
        };
        if text_field(&fields, "turn_state") != Some("open") && prior_status != "active" {
            discard_reservation(tx, &entry_id, inserted).await?;
            result.reason = Some(TransitionReason::Duplicate);
            return Ok(result);
        }

        let mut waits = take_array(&mut fields, "outstanding_wait_tokens");
        waits.retain(|wait| wait_fields(wait).is_some());
        let existing = waits
            .iter()
            .filter_map(wait_fields)
            .any(|(value, _)| value == token);
        let mut requests = take_array(&mut fields, "request_ids");
        requests.retain(|value| matches!(value, Json::Str(_)));
        let duplicate = existing || contains_request(&requests, token);
        if !duplicate {
            if waits.is_empty() {
                put_field(&mut fields, "prior_status", Json::Str(prior_status.into()));
            }
            if text_field(&fields, "provider_turn_key").is_none() {
                put_field(
                    &mut fields,
                    "provider_turn_key",
                    evidence.provider_turn_key.map_or(Json::Null, Json::Str),
                );
            }
            if let Some(request) = evidence
                .request_id
                .as_deref()
                .filter(|request| !request.is_empty() && !contains_request(&requests, request))
            {
                requests.push(Json::Str(request.into()));
            }
            if !contains_request(&requests, token) {
                requests.push(Json::Str(token.into()));
            }
            put_field(&mut fields, "generation", Json::Int(generation.to_string()));
            put_field(&mut fields, "turn_state", Json::Str("open".into()));
            put_field(&mut fields, "evidence_source", Json::Str(evidence.source));
            if let Some(cursor) = evidence.cursor {
                put_field(&mut fields, "cursor", cursor.as_ref().clone());
            }
            for (key, value) in [
                ("prior_status", Json::Str("idle".into())),
                ("disposition", Json::Null),
                ("provider_error", Json::Null),
                ("started_at", Json::Null),
                ("cursor", Json::Null),
                ("open_tools", Json::Array(Vec::new())),
            ] {
                if field(&fields, key).is_none() {
                    fields.push((key.into(), value));
                }
            }
            waits.push(Json::Object(vec![
                ("token".into(), Json::Str(token.into())),
                ("kind".into(), Json::Str(wait_kind(kind).into())),
                ("state".into(), Json::Str("open".into())),
                (
                    "request_id".into(),
                    evidence.request_id.map_or(Json::Null, Json::Str),
                ),
            ]));
        }
        let next_status = if duplicate && !existing {
            prior_status
        } else {
            wait_status(&waits).unwrap_or(prior_status)
        };
        if duplicate && next_status == prior_status {
            discard_reservation(tx, &entry_id, inserted).await?;
            result.reason = Some(TransitionReason::Duplicate);
            return Ok(result);
        }
        put_field(&mut fields, "outstanding_wait_tokens", Json::Array(waits));
        put_field(&mut fields, "request_ids", Json::Array(requests));
        write_turn_lifecycle(tx, &entry_id, &session_key, &Json::Object(fields)).await?;
        write_turn_status(tx, session_id, prior_status, next_status, status_sink).await?;
        result.applied = true;
        result.status = Some(next_status.into());
        Ok(result)
    })
    .await
    .map_err(|error| error.0)
}

/// Tool activity accompanying confirmed provider work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumedTool {
    Start,
    Finish,
}

/// Apply a resolution to one exact wait.
pub async fn resolve_wait(
    pool: &Pool,
    session_id: Uuid,
    token: &str,
    resolution: WaitResolution,
    evidence: TurnEvidence,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    if token.is_empty() {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "wait token is required",
        ));
    }
    apply_wait_observation(
        pool,
        session_id,
        WaitObservation::Resolve { token, resolution },
        evidence,
        status_sink,
    )
    .await
}

/// Confirm resumed provider work.
pub async fn resumed_work(
    pool: &Pool,
    session_id: Uuid,
    evidence: TurnEvidence,
    tool: Option<ResumedTool>,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    apply_wait_observation(
        pool,
        session_id,
        WaitObservation::Resume {
            tool,
            queued_prompt: None,
        },
        evidence,
        status_sink,
    )
    .await
}

/// Confirm resumed work using a queued-prompt fact observed before the transaction.
pub async fn resumed_work_with_queued_prompt(
    pool: &Pool,
    session_id: Uuid,
    evidence: TurnEvidence,
    tool: Option<ResumedTool>,
    queued_prompt: QueuedPromptObservation,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    apply_wait_observation(
        pool,
        session_id,
        WaitObservation::Resume {
            tool,
            queued_prompt: Some(queued_prompt),
        },
        evidence,
        status_sink,
    )
    .await
}

enum WaitObservation<'a> {
    Resolve {
        token: &'a str,
        resolution: WaitResolution,
    },
    Resume {
        tool: Option<ResumedTool>,
        queued_prompt: Option<QueuedPromptObservation>,
    },
}

async fn apply_wait_observation(
    pool: &Pool,
    session_id: Uuid,
    observation: WaitObservation<'_>,
    evidence: TurnEvidence,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    let session_key = session_id.to_string();
    let entry_id = format!("session:{session_key}");
    pool.transaction(None, async |tx| -> Result<_, TurnWriteError> {
        let (lifecycle, inserted) = lock_turn_lifecycle(tx, &entry_id, &session_key).await?;
        let fields = match lifecycle {
            Json::Object(fields) => fields,
            _ => Vec::new(),
        };
        let generation = turn_generation(&fields)?;
        let status = lock_session_status(tx, session_id).await?;
        let mut waits: Vec<_> = match field(&fields, "outstanding_wait_tokens") {
            Some(Json::Array(waits)) => waits.iter().filter(|wait| wait_fields(wait).is_some()).cloned().collect(),
            _ => Vec::new(),
        };
        let stored_key = text_field(&fields, "provider_turn_key");
        let queued_decision = match &observation {
            WaitObservation::Resume { queued_prompt: Some(prompt), .. }
                if evidence.provider_turn_key.as_deref() != stored_key =>
            {
                Some((prompt, prompt.decide(&fields, &evidence)))
            }
            _ => None,
        };
        let adoption = match queued_decision {
            Some((prompt, QueuedPromptDecision::Adopt)) => Some(prompt),
            _ => None,
        };
        let accepts_resolving_key = matches!(observation, WaitObservation::Resume { .. })
            && !waits.is_empty()
            && waits.iter().all(|wait| {
                matches!(wait, Json::Object(fields) if text_field(fields, "state") == Some("resolving"))
            });
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_) if matches!(queued_decision, Some((_, QueuedPromptDecision::Stale))) => {
                Some(TransitionReason::StaleProviderTurn)
            }
            Some(_) if evidence.generation.is_some_and(|value| value != generation) => {
                Some(TransitionReason::StaleGeneration)
            }
            Some(_) if adoption.is_none() && !accepts_resolving_key && evidence.provider_turn_key.as_deref()
                .zip(stored_key)
                .is_some_and(|(incoming, stored)| incoming != stored) =>
            {
                Some(TransitionReason::StaleProviderTurn)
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
        let Some(prior_status) = result.status.as_deref().filter(|_| result.reason.is_none()) else {
            discard_reservation(tx, &entry_id, inserted).await?;
            return Ok(result);
        };
        let mut updated = fields.clone();
        let generation = if let Some(prompt) = adoption {
            prompt.adopt(&mut updated, generation, prior_status)?
        } else {
            generation
        };
        let next_status = match observation {
            WaitObservation::Resolve { token, resolution } => {
                if !waits.iter().filter_map(wait_fields).any(|(value, _)| value == token) {
                    discard_reservation(tx, &entry_id, inserted).await?;
                    result.reason = Some(TransitionReason::Duplicate);
                    return Ok(result);
                }
                match resolution {
                    WaitResolution::Ambiguous => {
                        for wait in &mut waits {
                            if let Json::Object(entry) = wait
                                && matches!(field(entry, "token"), Some(Json::Str(value)) if value == token)
                            {
                                put_field(entry, "state", Json::Str("resolving".into()));
                            }
                        }
                        wait_status(&waits).unwrap_or(prior_status)
                    }
                    WaitResolution::Resumed | WaitResolution::Abandoned => {
                        waits.retain(|wait| wait_fields(wait).is_some_and(|(value, _)| value != token));
                        wait_status(&waits).unwrap_or(match resolution {
                            WaitResolution::Resumed => "active",
                            _ => "idle",
                        })
                    }
                }
            }
            WaitObservation::Resume { tool, .. } => {
                waits.clear();
                put_field(&mut updated, "turn_state", Json::Str("open".into()));
                if let Some(tool) = tool {
                    update_open_tools(&mut updated, tool, &evidence);
                }
                "active"
            }
        };
        put_field(&mut updated, "outstanding_wait_tokens", Json::Array(waits));
        apply_turn_evidence(&mut updated, &evidence, generation);
        if updated == fields && next_status == prior_status {
            discard_reservation(tx, &entry_id, inserted).await?;
            result.reason = Some(TransitionReason::Duplicate);
            return Ok(result);
        }
        write_turn_lifecycle(tx, &entry_id, &session_key, &Json::Object(updated)).await?;
        write_turn_status(tx, session_id, prior_status, next_status, status_sink).await?;
        result.applied = true;
        result.generation = generation;
        result.status = Some(next_status.into());
        result.queued_prompt_adopted = adoption.is_some();
        Ok(result)
    })
    .await
    .map_err(|error| error.0)
}

fn apply_turn_evidence(fields: &mut Vec<(String, Json)>, evidence: &TurnEvidence, generation: i64) {
    let mut requests = take_array(fields, "request_ids");
    requests.retain(|value| matches!(value, Json::Str(_)));
    if let Some(request) = evidence
        .request_id
        .as_deref()
        .filter(|request| !request.is_empty() && !contains_request(&requests, request))
    {
        requests.push(Json::Str(request.into()));
    }
    put_field(fields, "request_ids", Json::Array(requests));
    put_field(fields, "generation", Json::Int(generation.to_string()));
    if text_field(fields, "provider_turn_key").is_none() {
        put_field(
            fields,
            "provider_turn_key",
            evidence
                .provider_turn_key
                .clone()
                .map_or(Json::Null, Json::Str),
        );
    }
    put_field(
        fields,
        "evidence_source",
        Json::Str(evidence.source.clone()),
    );
    if let Some(cursor) = &evidence.cursor {
        put_field(fields, "cursor", cursor.as_ref().clone());
    }
    for (key, value) in [
        ("turn_state", Json::Str("terminal".into())),
        ("prior_status", Json::Str("idle".into())),
        ("disposition", Json::Null),
        ("provider_error", Json::Null),
        ("started_at", Json::Null),
        ("cursor", Json::Null),
        ("open_tools", Json::Array(Vec::new())),
    ] {
        if field(fields, key).is_none() {
            fields.push((key.into(), value));
        }
    }
}

fn update_open_tools(fields: &mut Vec<(String, Json)>, tool: ResumedTool, evidence: &TurnEvidence) {
    let request = evidence.request_id.as_deref().unwrap_or_default();
    let mut tools = take_array(fields, "open_tools");
    tools.retain(|entry| {
        matches!(entry, Json::Array(values)
            if matches!(values.as_slice(), [Json::Str(_), Json::Str(time)] if parse_turn_start(time).is_some()))
    });
    if (tool == ResumedTool::Finish || !request.is_empty())
        && let Some(position) = tools.iter().position(|entry| {
            matches!(entry, Json::Array(values)
                if matches!(values.as_slice(), [Json::Str(id), _] if id == request))
        })
    {
        tools.remove(position);
    }
    if tool == ResumedTool::Start {
        tools.push(Json::Array(vec![
            Json::Str(request.into()),
            Json::Str(turn_timestamp(evidence.event_time)),
        ]));
    }
    put_field(fields, "open_tools", Json::Array(tools));
}

fn turn_timestamp(timestamp: DateTime<Utc>) -> String {
    let nanos = timestamp.timestamp_subsec_nanos();
    let precision = if nanos == 0 {
        SecondsFormat::Secs
    } else if nanos.is_multiple_of(1_000) {
        SecondsFormat::Micros
    } else {
        SecondsFormat::Nanos
    };
    timestamp.to_rfc3339_opts(precision, false)
}

struct TurnWriteError(DomainError);

impl From<DomainError> for TurnWriteError {
    fn from(error: DomainError) -> Self {
        Self(error)
    }
}

impl From<TransactionError> for TurnWriteError {
    fn from(error: TransactionError) -> Self {
        Self(DomainError::internal(error))
    }
}

fn turn_generation(fields: &[(String, Json)]) -> Result<i64, DomainError> {
    match field(fields, "generation") {
        Some(Json::Int(value)) if !value.starts_with('-') => {
            value.parse::<i64>().map_err(DomainError::internal)
        }
        Some(Json::Bool(true)) => Ok(1),
        _ => Ok(0),
    }
}

async fn lock_session_status(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<String>, TurnWriteError> {
    // SES-2 takes the same advisory lock before locking the session row.
    tx.acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    let Some(row) = tx
        .query_opt(
            "SELECT status FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session_id],
        )
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(
        row.try_get::<_, Option<String>>(0)
            .map_err(DomainError::internal)?
            .unwrap_or_else(|| "idle".into()),
    ))
}

async fn discard_reservation(
    tx: &Transaction<'_>,
    entry_id: &str,
    inserted: bool,
) -> Result<(), TurnWriteError> {
    if inserted {
        tx.execute(
            "DELETE FROM attention_states WHERE entry_id = $1",
            &[&entry_id],
        )
        .await?;
    }
    Ok(())
}

async fn write_turn_lifecycle(
    tx: &Transaction<'_>,
    entry_id: &str,
    session_key: &str,
    lifecycle: &Json,
) -> Result<(), TurnWriteError> {
    let encoded = dumps(lifecycle, COMPACT).map_err(|_| {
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
    Ok(())
}

async fn write_turn_status(
    tx: &Transaction<'_>,
    session_id: Uuid,
    prior_status: &str,
    next_status: &str,
    status_sink: StatusSink,
) -> Result<(), TurnWriteError> {
    if prior_status != next_status
        && update_status_in(tx, session_id, next_status, None, status_sink)
            .await?
            .is_none()
    {
        return Err(
            DomainError::new(DomainErrorClass::Internal, "locked session disappeared").into(),
        );
    }
    Ok(())
}

fn put_field(fields: &mut Vec<(String, Json)>, key: &str, value: Json) {
    if let Some((_, stored)) = fields.iter_mut().find(|(name, _)| name == key) {
        *stored = value;
    } else {
        fields.push((key.into(), value));
    }
}

fn take_array(fields: &mut [(String, Json)], key: &str) -> Vec<Json> {
    match fields.iter_mut().find(|(name, _)| name == key) {
        Some((_, Json::Array(values))) => std::mem::take(values),
        _ => Vec::new(),
    }
}

fn contains_request(requests: &[Json], request: &str) -> bool {
    requests
        .iter()
        .any(|value| matches!(value, Json::Str(value) if value == request))
}

fn wait_kind(kind: WaitKind) -> &'static str {
    match kind {
        WaitKind::Input => "input",
        WaitKind::Approval => "approval",
        WaitKind::Handoff => "handoff",
    }
}

fn wait_fields(wait: &Json) -> Option<(&str, &str)> {
    let Json::Object(fields) = wait else {
        return None;
    };
    let Some(Json::Str(token)) = field(fields, "token") else {
        return None;
    };
    let kind = text_field(fields, "kind")?;
    matches!(kind, "input" | "approval" | "handoff").then_some((token, kind))
}

fn wait_status(waits: &[Json]) -> Option<&'static str> {
    [
        ("input", "awaiting_input"),
        ("approval", "awaiting_approval"),
        ("handoff", "awaiting_handoff"),
    ]
    .into_iter()
    .find(|(kind, _)| {
        waits
            .iter()
            .filter_map(wait_fields)
            .any(|(_, stored)| stored == *kind)
    })
    .map(|(_, status)| status)
}

async fn lock_turn_lifecycle(
    tx: &Transaction<'_>,
    entry_id: &str,
    session_key: &str,
) -> Result<(Json, bool), TurnWriteError> {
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
