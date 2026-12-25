//! Pure projection of resolved observation evidence into the AG-3 owner model.

use chrono::DateTime;
use gobby_agents::turn::TurnEvidence;
use gobby_workflows::event::HookEvent;

/// The observation could not be represented in the owner model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnEvidenceProjectionError;

impl std::fmt::Display for TurnEvidenceProjectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the observation's time is out of range")
    }
}

impl std::error::Error for TurnEvidenceProjectionError {}

/// Produce evidence without routing events or invoking the reducer.
pub fn project_turn_evidence(
    event: &HookEvent,
) -> Result<TurnEvidence, TurnEvidenceProjectionError> {
    let lifecycle = &event.lifecycle;
    let event_time = DateTime::from_timestamp(
        event.timestamp.unix_timestamp(),
        event.timestamp.nanosecond(),
    )
    .ok_or(TurnEvidenceProjectionError)?;
    Ok(TurnEvidence {
        source: event.source.as_str().to_owned(),
        generation: None,
        provider_turn_key: lifecycle.provider_turn_key.clone(),
        request_id: lifecycle.request_id.clone(),
        cursor: lifecycle.protocol_cursor.clone(),
        event_time,
    })
}

#[cfg(test)]
mod tests;
