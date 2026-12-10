//! Pure projection of resolved observation evidence into the AG-3 owner model.

use chrono::DateTime;
use gobby_agents::turn::{Cursor, TurnEvidence};
use gobby_core::json::Json;
use gobby_workflows::event::HookEvent;

/// The observation could not be represented in the owner model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnEvidenceProjectionError;

/// Produce evidence without routing events or invoking the reducer.
pub fn project_turn_evidence(
    event: &HookEvent,
) -> Result<TurnEvidence, TurnEvidenceProjectionError> {
    let lifecycle = &event.lifecycle;
    let cursor = match lifecycle.protocol_cursor.as_ref().map(AsRef::as_ref) {
        None => None,
        Some(Json::Str(text)) => Some(Cursor::Text(text.clone())),
        Some(Json::Int(digits)) => Some(Cursor::Offset(
            digits.parse().map_err(|_| TurnEvidenceProjectionError)?,
        )),
        Some(_) => return Err(TurnEvidenceProjectionError),
    };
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
        cursor,
        event_time,
    })
}

#[cfg(test)]
mod tests;
