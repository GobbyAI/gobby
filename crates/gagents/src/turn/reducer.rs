use super::{
    BoxFut, Pool, StatusSink, TurnDisposition, TurnError, TurnEvidence, TurnReducer, TurnSnapshot,
    TurnTransition, Uuid, WaitKind, WaitResolution,
};

pub async fn current_turn(
    _pool: &Pool,
    _session_id: Uuid,
) -> Result<Option<TurnSnapshot>, TurnError> {
    Ok(None)
}

pub struct DatabaseTurnReducer;

impl DatabaseTurnReducer {
    pub fn new(_pool: Pool, _status_sink: StatusSink) -> Self {
        Self
    }
}

impl TurnReducer for DatabaseTurnReducer {
    fn current(&self, _session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>> {
        Box::pin(async { Ok(None) })
    }

    fn end_turn(
        &self,
        _session_id: Uuid,
        _disposition: TurnDisposition,
        _evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }

    fn enter_wait<'a>(
        &'a self,
        _session_id: Uuid,
        _kind: WaitKind,
        _token: &'a str,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }

    fn resolve_wait<'a>(
        &'a self,
        _session_id: Uuid,
        _token: &'a str,
        _resolution: WaitResolution,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }
}
