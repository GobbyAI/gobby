//! Terminal observations for the in-process turn reducer.

use gobby_core::domain_error::DomainError;
use gobby_core::json::Json;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::stop::count_active_waits;
use uuid::Uuid;

use super::queued_prompt::QueuedPromptDecision;
use super::{
    QueuedPromptObservation, TransitionReason, TurnDisposition, TurnEvidence, TurnTransition,
    TurnWriteError, apply_turn_evidence, discard_reservation, lock_session_status,
    lock_turn_lifecycle, put_field, text_field, turn_generation, write_turn_lifecycle,
    write_turn_status,
};

/// Apply terminal evidence and an optional queued prompt observed before the transaction.
pub async fn end_turn(
    pool: &Pool,
    session_id: Uuid,
    disposition: TurnDisposition,
    evidence: TurnEvidence,
    queued_prompt: Option<QueuedPromptObservation>,
    status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    let awaiting_reply = matches!(
        disposition,
        TurnDisposition::Completed | TurnDisposition::EndedNonUser
    ) && armed_coordination_wait(pool, session_id).await;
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
        // Unlike resumed work, an old end event can still carry the stored key
        // after a newer queued prompt has been observed.
        let queued_decision = queued_prompt
            .as_ref()
            .filter(|_| disposition != TurnDisposition::Unknown)
            .map(|prompt| prompt.decide(&fields, &evidence));
        let adoption = queued_prompt
            .as_ref()
            .filter(|_| queued_decision == Some(QueuedPromptDecision::Adopt));
        let reason = match status.as_deref() {
            None => Some(TransitionReason::SessionNotFound),
            Some("expired" | "deleted") => Some(TransitionReason::SessionTerminal),
            Some(_) if queued_decision == Some(QueuedPromptDecision::Stale) => {
                Some(TransitionReason::StaleProviderTurn)
            }
            Some(_) if evidence.generation.is_some_and(|value| value != generation) => {
                Some(TransitionReason::StaleGeneration)
            }
            Some(_)
                if adoption.is_none()
                    && evidence
                        .provider_turn_key
                        .as_deref()
                        .zip(text_field(&fields, "provider_turn_key"))
                        .is_some_and(|(incoming, stored)| incoming != stored) =>
            {
                Some(TransitionReason::StaleProviderTurn)
            }
            Some(_) if disposition == TurnDisposition::Unknown => Some(TransitionReason::Duplicate),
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
            if matches!(
                result.reason,
                Some(TransitionReason::StaleGeneration | TransitionReason::StaleProviderTurn)
            ) {
                tracing::info!(%session_id, ?disposition, reason = ?result.reason,
                    source = %evidence.source, observed_generation = ?evidence.generation,
                    generation, status = ?result.status, "Rejected stale turn end");
            }
            return Ok(result);
        };

        let next_status = match (prior_status, disposition, awaiting_reply) {
            ("paused", _, _) => "paused",
            (_, TurnDisposition::UserInterrupted, _) => "interrupted",
            (_, _, true) => "waiting",
            _ => "idle",
        };
        let mut updated = fields.clone();
        let generation = if let Some(prompt) = adoption {
            prompt.adopt(&mut updated, generation, prior_status)?
        } else {
            generation
        };
        apply_turn_evidence(&mut updated, &evidence, generation);
        let disposition_name = match disposition {
            TurnDisposition::Completed => "completed",
            TurnDisposition::EndedNonUser => "ended_non_user",
            TurnDisposition::UserInterrupted => "user_interrupted",
            TurnDisposition::Unknown => "unknown",
        };
        for (key, value) in [
            ("turn_state", Json::Str("terminal".into())),
            ("disposition", Json::Str(disposition_name.into())),
            ("outstanding_wait_tokens", Json::Array(Vec::new())),
            ("open_tools", Json::Array(Vec::new())),
        ] {
            put_field(&mut updated, key, value);
        }
        let cleared_attention = if disposition == TurnDisposition::Completed {
            put_field(&mut updated, "provider_error", Json::Null);
            tx.execute(
                "UPDATE attention_states SET state = NULL, reason = NULL, kind = NULL
                 WHERE entry_id = $1 AND reason = 'provider_error'",
                &[&entry_id],
            )
            .await?
                != 0
        } else {
            false
        };
        if updated == fields && next_status == prior_status && !cleared_attention {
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

async fn armed_coordination_wait(pool: &Pool, session_id: Uuid) -> bool {
    let client = match pool.get().await {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%session_id, %error, "Could not read coordination waits before ending turn");
            return false;
        }
    };
    match count_active_waits(&client, session_id).await {
        Ok(count) => count != 0,
        Err(error) => {
            tracing::warn!(%session_id, %error, "Could not read coordination waits before ending turn");
            false
        }
    }
}
