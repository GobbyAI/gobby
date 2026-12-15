//! Pending-inbox decisions for an already-resolved session.

use std::{collections::HashSet, fmt};

use gobby_core::{
    postgres_pool::{Pool, Transaction, TransactionError},
    session_variables::{SessionVariableError, SessionVariableMutation, mutate_in},
};
use gobby_sessions::{hook_rows::HookMutationScope, variables::stored_or_default};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    QueueCodecError,
    state::{BRIEFING_VARIABLE, DELIVERY_VARIABLE, read_delivery, read_queue},
};

const RETENTION_SECONDS: f64 = 3_600.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingInboxDecision {
    Retain,
    Requeued,
}

/// The result of checking an inbox carrier for an admitted session scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopedPendingInboxDecision {
    ScopeChanged,
    MissingCarrier,
    Decision(PendingInboxDecision),
}

#[derive(Debug)]
pub enum PendingContextError {
    Storage(SessionVariableError),
    Codec(QueueCodecError),
}

impl fmt::Display for PendingContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => fmt::Display::fmt(error, formatter),
            Self::Codec(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for PendingContextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Codec(error) => Some(error),
        }
    }
}

impl From<SessionVariableError> for PendingContextError {
    fn from(error: SessionVariableError) -> Self {
        Self::Storage(error)
    }
}

impl From<TransactionError> for PendingContextError {
    fn from(error: TransactionError) -> Self {
        Self::Storage(error.into())
    }
}

/// Decide from durable session state; an expired matching delivery is requeued
/// only if it still matches at the scoped mutation lock. The caller resolves
/// the session and validates that the age is finite and nonnegative.
pub async fn decide_pending_inbox_for_session(
    pool: &Pool,
    session_id: Uuid,
    envelope_id: &str,
    age_seconds: f64,
) -> Result<Option<PendingInboxDecision>, PendingContextError> {
    pool.transaction(None, async |tx| {
        decide_pending_inbox_in(tx, session_id, envelope_id, age_seconds).await
    })
    .await
}

/// Revalidate replay authority before reading or requeueing the carrier.
pub async fn decide_pending_inbox_for_session_in_scope(
    pool: &Pool,
    session_id: Uuid,
    scope: HookMutationScope,
    envelope_id: &str,
    age_seconds: f64,
) -> Result<ScopedPendingInboxDecision, PendingContextError> {
    let lock = SessionVariableMutation { session_id };
    pool.transaction(Some(&lock), async |tx| {
        // Keep the matched scope stable through the carrier decision and any write.
        if tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
                 FOR SHARE",
                &[&session_id, &scope.machine_id, &scope.project_id],
            )
            .await?
            .is_none()
        {
            return Ok(ScopedPendingInboxDecision::ScopeChanged);
        }
        Ok(
            decide_pending_inbox_in(tx, session_id, envelope_id, age_seconds)
                .await?
                .map_or(
                    ScopedPendingInboxDecision::MissingCarrier,
                    ScopedPendingInboxDecision::Decision,
                ),
        )
    })
    .await
}

async fn decide_pending_inbox_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
    envelope_id: &str,
    age_seconds: f64,
) -> Result<Option<PendingInboxDecision>, PendingContextError> {
    let stored = stored_or_default(tx, session_id, DELIVERY_VARIABLE).await?;
    let decision = classify_pending_delivery(stored.as_ref(), envelope_id, age_seconds)
        .map_err(PendingContextError::Codec)?;
    if decision != Some(PendingInboxDecision::Requeued) {
        return Ok(decision);
    }
    mutate_in(
        tx,
        session_id,
        &[BRIEFING_VARIABLE, DELIVERY_VARIABLE],
        false,
        |variables| requeue_current(variables, envelope_id),
    )
    .await?
    .map_err(PendingContextError::Codec)
}

fn classify_pending_delivery(
    delivery: Option<&Value>,
    envelope_id: &str,
    age_seconds: f64,
) -> Result<Option<PendingInboxDecision>, QueueCodecError> {
    if !read_delivery(delivery)?.is_some_and(|delivery| delivery.envelope_id == envelope_id) {
        return Ok(None);
    }
    Ok(Some(if age_seconds < RETENTION_SECONDS {
        PendingInboxDecision::Retain
    } else {
        PendingInboxDecision::Requeued
    }))
}

fn requeue_current(
    variables: &mut Map<String, Value>,
    envelope_id: &str,
) -> (Result<Option<PendingInboxDecision>, QueueCodecError>, bool) {
    let current = match read_delivery(variables.get(DELIVERY_VARIABLE)) {
        Ok(Some(delivery)) if delivery.envelope_id == envelope_id => delivery,
        Ok(_) => return (Ok(None), false),
        Err(error) => return (Err(error), false),
    };
    let mut queued = match read_queue(variables.get(BRIEFING_VARIABLE)) {
        Ok(queue) => queue,
        Err(error) => return (Err(error), false),
    };
    let mut claimed = current.components;
    let claimed_ids: HashSet<&str> = claimed
        .pending()
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    // The legacy decision excludes exact claimed IDs only. Preserve the
    // order and multiplicity of all other queued entries, including pages.
    queued
        .components
        .retain(|item| !claimed_ids.contains(item.id.as_str()));
    claimed.components.extend(queued.components);
    let encoded = match serde_json::to_value(claimed) {
        Ok(value) => value,
        Err(_) => return (Err(QueueCodecError), false),
    };
    variables.insert(BRIEFING_VARIABLE.to_owned(), encoded);
    variables.remove(DELIVERY_VARIABLE);
    (Ok(Some(PendingInboxDecision::Requeued)), true)
}

#[cfg(test)]
mod tests;
