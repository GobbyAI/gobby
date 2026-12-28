use std::sync::Arc;

use gobby_sessions::hook_rows::HookMutationScope;

use super::{
    BoxFut, DomainError, Json, Pool, StatusSink, TurnDisposition, TurnError, TurnEvidence,
    TurnReducer, TurnSnapshot, TurnTransition, TurnWriteError, Uuid, WaitKind, WaitResolution,
    end_turn, enter_wait, field, resolve_wait, text_field, turn_generation, wait_fields,
};

/// Read the persisted turn identity for a session without reserving an attention row.
/// Missing or non-object lifecycle state has no persisted identity.
pub async fn current_turn(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<TurnSnapshot>, TurnError> {
    let entry_id = format!("session:{session_id}");
    pool.read_snapshot(async |tx| -> Result<_, TurnWriteError> {
        let Some(row) = tx
            .query_opt(
                "SELECT (payload -> 'turn_lifecycle')::text
                 FROM attention_states WHERE entry_id = $1",
                &[&entry_id],
            )
            .await?
        else {
            return Ok(None);
        };
        let value: Option<String> = row.try_get(0).map_err(DomainError::internal)?;
        let lifecycle = value
            .as_deref()
            .map(Json::parse)
            .transpose()
            .map_err(DomainError::internal)?;
        let Some(Json::Object(fields)) = lifecycle else {
            return Ok(None);
        };
        Ok(Some(TurnSnapshot {
            generation: turn_generation(&fields)?,
            provider_turn_key: text_field(&fields, "provider_turn_key").map(str::to_owned),
        }))
    })
    .await
    .map_err(|error| storage_error(error.0))
}

/// Database-backed implementation of the in-process turn reducer seam.
pub struct DatabaseTurnReducer {
    pool: Arc<Pool>,
    status_sink: StatusSink,
}

impl DatabaseTurnReducer {
    pub fn new(pool: impl Into<Arc<Pool>>, status_sink: StatusSink) -> Self {
        Self {
            pool: pool.into(),
            status_sink,
        }
    }

    /// Read status, generation and protected waits under one scoped session snapshot.
    /// A missing binding or malformed lifecycle is unavailable to the caller.
    pub async fn continuation_state(
        pool: &Pool,
        session_id: Uuid,
        scope: HookMutationScope,
        source: &str,
        external_id: &str,
        terminal_id: Uuid,
    ) -> Result<Option<(String, i64, bool)>, TurnError> {
        let entry_id = format!("session:{session_id}");
        let terminal = terminal_id.to_string();
        pool.read_snapshot(async |tx| -> Result<_, TurnWriteError> {
            let Some(row) = tx
                .query_opt(
                    "SELECT s.status, a.entry_id IS NOT NULL,
                            COALESCE(jsonb_typeof(a.payload) = 'object', false),
                            (a.payload -> 'turn_lifecycle')::text
                 FROM sessions s LEFT JOIN attention_states a ON a.entry_id = $7
                 WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
                   AND s.source = $4 AND s.external_id = $5 AND s.session_type = 'terminal'
                   AND s.terminal_context ->> 'gobby_terminal_id' = $6",
                    &[
                        &session_id,
                        &scope.machine_id,
                        &scope.project_id,
                        &source,
                        &external_id,
                        &terminal,
                        &entry_id,
                    ],
                )
                .await?
            else {
                return Ok(None);
            };
            let Some(status): Option<String> = row.try_get(0).map_err(DomainError::internal)?
            else {
                return Ok(None);
            };
            let has_attention: bool = row.try_get(1).map_err(DomainError::internal)?;
            if !has_attention {
                return Ok(Some((status, 0, false)));
            }
            let object_payload: bool = row.try_get(2).map_err(DomainError::internal)?;
            if !object_payload {
                return Ok(None);
            }
            let lifecycle: Option<String> = row.try_get(3).map_err(DomainError::internal)?;
            let Some(lifecycle) = lifecycle else {
                return Ok(Some((status, 0, false)));
            };
            let Json::Object(fields) = Json::parse(&lifecycle).map_err(DomainError::internal)?
            else {
                return Ok(None);
            };
            match field(&fields, "generation") {
                Some(Json::Int(value)) if !value.starts_with('-') => {}
                Some(Json::Bool(_)) => {}
                _ => return Ok(None),
            }
            let Some(Json::Array(waits)) = field(&fields, "outstanding_wait_tokens") else {
                return Ok(None);
            };
            let mut protected_wait = false;
            for wait in waits {
                let Some((token, kind)) = wait_fields(wait) else {
                    return Ok(None);
                };
                if token.is_empty() {
                    return Ok(None);
                }
                protected_wait |= matches!(kind, "input" | "approval");
            }
            Ok(Some((status, turn_generation(&fields)?, protected_wait)))
        })
        .await
        .map_err(|error| storage_error(error.0))
    }
}

impl TurnReducer for DatabaseTurnReducer {
    fn current(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>> {
        Box::pin(current_turn(&self.pool, session_id))
    }

    fn end_turn(
        &self,
        session_id: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            end_turn::end_turn(
                &self.pool,
                session_id,
                disposition,
                evidence,
                None,
                self.status_sink.clone(),
            )
            .await
            .map_err(storage_error)
        })
    }

    fn enter_wait<'a>(
        &'a self,
        session_id: Uuid,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            if token.is_empty() {
                return Err(TurnError::InvalidToken);
            }
            enter_wait(
                &self.pool,
                session_id,
                kind,
                token,
                evidence,
                self.status_sink.clone(),
            )
            .await
            .map_err(storage_error)
        })
    }

    fn resolve_wait<'a>(
        &'a self,
        session_id: Uuid,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            if token.is_empty() {
                return Err(TurnError::InvalidToken);
            }
            resolve_wait(
                &self.pool,
                session_id,
                token,
                resolution,
                evidence,
                self.status_sink.clone(),
            )
            .await
            .map_err(storage_error)
        })
    }
}

fn storage_error(error: DomainError) -> TurnError {
    TurnError::Storage(error.to_string())
}
