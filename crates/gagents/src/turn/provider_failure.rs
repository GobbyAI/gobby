//! Provider failure observations for the in-process turn reducer.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::{
    TransitionReason, TurnEvidence, TurnTransition, TurnWriteError, apply_turn_evidence,
    discard_reservation, field, lock_session_status, lock_turn_lifecycle, provider_error,
    put_field, text_field, turn_generation, write_turn_lifecycle, write_turn_status,
};

/// Open a provider-error attention episode for the current terminal failure.
/// Returns whether the episode or its provider error metadata changed.
pub async fn block_provider_failure(
    pool: &Pool,
    session_id: Uuid,
    generation: i64,
    attempts: u64,
) -> Result<bool, DomainError> {
    let entry_id = format!("session:{session_id}");
    pool.transaction(None, async |tx| -> Result<_, TurnWriteError> {
        let row = tx
            .query_opt(
                "SELECT (payload -> 'turn_lifecycle')::text
                 FROM attention_states WHERE entry_id = $1 FOR UPDATE",
                &[&entry_id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let stored: Option<String> = row.try_get(0).map_err(DomainError::internal)?;
        let Some(stored) = stored else {
            return Ok(false);
        };
        let Json::Object(lifecycle) = Json::parse(&stored).map_err(DomainError::internal)? else {
            return Ok(false);
        };
        if text_field(&lifecycle, "turn_state") != Some("terminal")
            || turn_generation(&lifecycle)? != generation
        {
            return Ok(false);
        }
        let Json::Object(failure) = provider_error(&lifecycle) else {
            return Ok(false);
        };
        let (
            Some(error_type),
            Some(message),
            Some(Json::Int(stored_attempts)),
            Some(Json::Int(failure_generation)),
        ) = (
            text_field(&failure, "error_type"),
            text_field(&failure, "message"),
            field(&failure, "attempts"),
            field(&failure, "generation"),
        )
        else {
            return Ok(false);
        };
        if stored_attempts.parse::<u64>().ok() != Some(attempts)
            || failure_generation.parse::<i64>().ok() != Some(generation)
        {
            return Ok(false);
        }
        write_failure_block(tx, &entry_id, generation, attempts, error_type, message).await
    })
    .await
    .map_err(|error| error.0)
}

/// Failure details and the resume budget selected by the caller.
#[derive(Clone, Copy, Debug)]
pub struct ProviderFailure<'a> {
    pub error_type: &'a str,
    pub message: &'a str,
    pub retryable: bool,
    pub max_resumes: u64,
}

/// Persist one provider failure per terminal generation.
pub async fn record_provider_failure(
    pool: &Pool,
    session_id: Uuid,
    failure: ProviderFailure<'_>,
    evidence: TurnEvidence,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    let session_key = session_id.to_string();
    let entry_id = format!("session:{session_key}");
    pool.transaction(None, async |tx| -> Result<_, TurnWriteError> {
        let (lifecycle, inserted) = lock_turn_lifecycle(tx, &entry_id, &session_key).await?;
        let mut fields = match lifecycle {
            Json::Object(fields) => fields,
            _ => Vec::new(),
        };
        let generation = turn_generation(&fields)?;
        let generation_text = generation.to_string();
        let status = lock_session_status(tx, session_id).await?;
        let previous = match provider_error(&fields) {
            Json::Object(previous) => previous,
            _ => Vec::new(),
        };
        let already_recorded = text_field(&fields, "turn_state") == Some("terminal")
            && matches!(field(&previous, "generation"), Some(Json::Int(value)) if value == &generation_text);
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_) if evidence.generation.is_some_and(|value| value != generation) => {
                Some(TransitionReason::StaleGeneration)
            }
            Some(_) if evidence.provider_turn_key.as_deref()
                .zip(text_field(&fields, "provider_turn_key"))
                .is_some_and(|(incoming, stored)| incoming != stored) =>
            {
                Some(TransitionReason::StaleProviderTurn)
            }
            Some(_) if already_recorded => Some(TransitionReason::Duplicate),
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

        let previous_attempts = match field(&previous, "attempts") {
            Some(Json::Int(attempts)) => attempts.parse::<u64>().map_err(DomainError::internal)?,
            _ => 0,
        };
        let attempts = previous_attempts.checked_add(1).ok_or_else(|| {
            DomainError::new(DomainErrorClass::Internal, "provider failure attempt count overflow")
        })?;
        apply_turn_evidence(&mut fields, &evidence, generation);
        put_field(&mut fields, "turn_state", Json::Str("terminal".into()));
        put_field(&mut fields, "outstanding_wait_tokens", Json::Array(Vec::new()));
        put_field(&mut fields, "provider_error", Json::Object(vec![
            ("error_type".into(), Json::Str(failure.error_type.into())),
            ("message".into(), Json::Str(failure.message.into())),
            ("attempts".into(), Json::Int(attempts.to_string())),
            ("retryable".into(), Json::Bool(failure.retryable)),
            ("generation".into(), Json::Int(generation_text)),
        ]));
        write_turn_lifecycle(tx, &entry_id, &session_key, &Json::Object(fields)).await?;
        if !failure.retryable || attempts > failure.max_resumes {
            write_failure_block(tx, &entry_id, generation, attempts, failure.error_type, failure.message).await?;
        }
        let next_status = if prior_status == "paused" { "paused" } else { "idle" };
        write_turn_status(tx, session_id, prior_status, next_status, status_sink).await?;
        result.applied = true;
        result.status = Some(next_status.into());
        Ok(result)
    })
    .await
    .map_err(|error| error.0)
}

async fn write_failure_block(
    tx: &Transaction<'_>,
    entry_id: &str,
    generation: i64,
    attempts: u64,
    error_type: &str,
    message: &str,
) -> Result<bool, TurnWriteError> {
    let fingerprint = format!("provider_error:{generation}:{attempts}");
    let attention_id = Uuid::new_v4().to_string();
    let updated = tx.execute(
        "WITH episode AS (
            SELECT entry_id, (state, reason, kind, fingerprint) IS DISTINCT FROM
                ('blocked', 'provider_error', 'non_actionable', $2::text) AS is_new
            FROM attention_states WHERE entry_id = $1
         )
         UPDATE attention_states AS attention
         SET state = 'blocked', reason = 'provider_error', kind = 'non_actionable', fingerprint = $2,
             attention_id = CASE WHEN episode.is_new THEN $3 ELSE attention.attention_id END,
             since = CASE WHEN episode.is_new THEN now() ELSE attention.since END,
             seen_at = CASE WHEN episode.is_new THEN NULL ELSE attention.seen_at END,
             updated_at = now(),
             payload = jsonb_set(jsonb_set(attention.payload, '{error_type}', to_jsonb($4::text)),
                '{message}', to_jsonb($5::text))
         FROM episode WHERE attention.entry_id = episode.entry_id
           AND (episode.is_new
                OR attention.payload -> 'error_type' IS DISTINCT FROM to_jsonb($4::text)
                OR attention.payload -> 'message' IS DISTINCT FROM to_jsonb($5::text))",
        &[&entry_id, &fingerprint, &attention_id, &error_type, &message],
    ).await?;
    Ok(updated != 0)
}
