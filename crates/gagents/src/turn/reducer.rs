use super::{
    BoxFut, DomainError, Json, Pool, StatusSink, TurnDisposition, TurnError, TurnEvidence,
    TurnReducer, TurnSnapshot, TurnTransition, TurnWriteError, Uuid, WaitKind, WaitResolution,
    end_turn, enter_wait, resolve_wait, text_field, turn_generation,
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
    pool: Pool,
    status_sink: StatusSink,
}

impl DatabaseTurnReducer {
    pub fn new(pool: Pool, status_sink: StatusSink) -> Self {
        Self { pool, status_sink }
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
