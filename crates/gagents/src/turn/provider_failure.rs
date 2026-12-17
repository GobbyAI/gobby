//! Provider failure observations for the in-process turn reducer.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::{
    TransitionReason, TurnEvidence, TurnTransition, TurnWriteError, apply_turn_evidence,
    discard_reservation, field, lock_session_status, lock_turn_lifecycle, provider_error,
    put_field, text_field, turn_generation, write_turn_lifecycle, write_turn_status,
};

#[derive(Debug, Eq, PartialEq)]
pub struct CurrentProviderFailure {
    pub generation: i64,
    pub attempts: u64,
    pub error_type: String,
    pub terminal: bool,
}

/// Read the provider failure belonging to an admitted session binding.
pub async fn current_provider_failure(
    pool: &Pool,
    session: Uuid,
    scope: HookMutationScope,
    source: &str,
    external_id: &str,
) -> Result<Option<CurrentProviderFailure>, DomainError> {
    let entry_id = format!("session:{session}");
    let row = pool
        .get()
        .await
        .map_err(DomainError::internal)?
        .query_opt(
            "SELECT (a.payload -> 'turn_lifecycle')::text FROM sessions s
             JOIN attention_states a ON a.session_id = s.id::text AND a.entry_id = $6
             WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
               AND s.source = $4 AND s.external_id = $5",
            &[
                &session,
                &scope.machine_id,
                &scope.project_id,
                &source,
                &external_id,
                &entry_id,
            ],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored: Option<String> = row.try_get(0).map_err(DomainError::internal)?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let Json::Object(lifecycle) = Json::parse(&stored).map_err(DomainError::internal)? else {
        return Ok(None);
    };
    let Json::Object(failure) = provider_error(&lifecycle) else {
        return Ok(None);
    };
    let (Some(error_type), Some(Json::Int(attempts)), Some(Json::Int(failure_generation))) = (
        text_field(&failure, "error_type"),
        field(&failure, "attempts"),
        field(&failure, "generation"),
    ) else {
        return Ok(None);
    };
    let generation = turn_generation(&lifecycle)?;
    if failure_generation.parse::<i64>().ok() != Some(generation) {
        return Ok(None);
    }
    Ok(Some(CurrentProviderFailure {
        generation,
        attempts: attempts.parse().map_err(DomainError::internal)?,
        error_type: error_type.to_owned(),
        terminal: text_field(&lifecycle, "turn_state") == Some("terminal"),
    }))
}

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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::{postgres::connect_readwrite_without_grant, postgres_pool::PoolSettings};
    use gobby_test_support::{
        database::start_run_database,
        hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
    };
    use serde_json::json;

    use super::*;

    #[test]
    fn provider_failure_reads_only_the_admitted_session() -> anyhow::Result<()> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        anyhow::ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = start_run_database(&guard)?;
        let mut admin = connect_readwrite_without_grant(database.url())?;
        admin.batch_execute(
            "CREATE TABLE sessions (id uuid PRIMARY KEY, machine_id uuid, project_id uuid,
                                    source text, external_id text, status text);
             CREATE TABLE attention_states (entry_id text PRIMARY KEY, session_id text, payload jsonb);
             GRANT SELECT ON sessions, attention_states TO gobby_daemon_runtime;",
        )?;
        let scope = HookMutationScope {
            machine_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let admitted = Uuid::from_u128(3);
        let neighbor = Uuid::from_u128(4);
        for (id, external, attempts) in [(admitted, "owned", 2), (neighbor, "neighbor", 9)] {
            admin.execute(
                "INSERT INTO sessions VALUES ($1, $2, $3, 'claude', $4, 'idle')",
                &[&id, &scope.machine_id, &scope.project_id, &external],
            )?;
            admin.execute(
                "INSERT INTO attention_states VALUES ($1, $2, $3)",
                &[
                    &format!("session:{id}"),
                    &id.to_string(),
                    &json!({ "turn_lifecycle": {
                        "generation": 8, "turn_state":"terminal", "provider_error": {
                            "generation":8, "attempts":attempts, "error_type":"server_error",
                            "message":"do not expose this", "retryable":true,
                        }
                    }}),
                ],
            )?;
        }
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-provider-failure-read-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let other_project = HookMutationScope {
            project_id: Uuid::from_u128(5),
            ..scope
        };

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                assert_eq!(
                    current_provider_failure(&pool, neighbor, scope, "claude", "owned").await?,
                    None
                );
                assert_eq!(
                    current_provider_failure(&pool, admitted, other_project, "claude", "owned")
                        .await?,
                    None
                );
                assert_eq!(
                    current_provider_failure(&pool, admitted, scope, "codex", "owned").await?,
                    None
                );
                assert_eq!(
                    current_provider_failure(&pool, admitted, scope, "claude", "owned").await?,
                    Some(CurrentProviderFailure {
                        generation: 8,
                        attempts: 2,
                        error_type: "server_error".into(),
                        terminal: true
                    })
                );
                Ok(())
            })
    }
}
