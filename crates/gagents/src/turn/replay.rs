//! Duplicate begin checks against the locked turn lifecycle.

use chrono::{DateTime, Utc};
use gobby_core::json::Json;

use super::{TurnEvidence, text_field};
use crate::attention::parse_turn_start;

/// Freshness evidence for a detached begin, before adapters can synthesize an event time.
#[derive(Clone, Copy, Debug)]
pub struct KeylessBeginReplay {
    pub enqueued_at: Option<DateTime<Utc>>,
}

pub(super) fn duplicate_begin(
    fields: &[(String, Json)],
    generation: i64,
    evidence: &TurnEvidence,
    replay: Option<KeylessBeginReplay>,
) -> bool {
    if let Some(key) = evidence.provider_turn_key.as_deref() {
        return text_field(fields, "turn_state") == Some("open")
            && text_field(fields, "provider_turn_key") == Some(key);
    }

    replay.is_some_and(|replay| {
        generation > 0
            && !replay
                .enqueued_at
                .zip(text_field(fields, "started_at").and_then(parse_turn_start))
                .is_some_and(|(enqueued_at, started_at)| enqueued_at > started_at)
    })
}
