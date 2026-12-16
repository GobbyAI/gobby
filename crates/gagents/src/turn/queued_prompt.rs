use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;

use super::{TurnEvidence, put_field, text_field, turn_timestamp};
use crate::attention::parse_turn_start;

/// The latest queued prompt observed by the provider's transcript reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptObservation {
    pub provider_turn_key: String,
    pub submitted_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueuedPromptDecision {
    Ignore,
    Stale,
    Adopt,
}

impl QueuedPromptObservation {
    pub(super) fn decide(
        &self,
        fields: &[(String, Json)],
        evidence: &TurnEvidence,
    ) -> QueuedPromptDecision {
        let Some(incoming_key) = evidence.provider_turn_key.as_deref() else {
            return QueuedPromptDecision::Ignore;
        };
        let Some(started_at) = text_field(fields, "started_at").and_then(parse_turn_start) else {
            return QueuedPromptDecision::Ignore;
        };
        if evidence.source != "claude"
            || self.provider_turn_key.trim().is_empty()
            || text_field(fields, "provider_turn_key") == Some(self.provider_turn_key.as_str())
            || self.submitted_at <= started_at
        {
            return QueuedPromptDecision::Ignore;
        }
        if incoming_key != self.provider_turn_key
            || evidence.generation.is_some()
            || self.submitted_at > evidence.event_time
        {
            return QueuedPromptDecision::Stale;
        }
        QueuedPromptDecision::Adopt
    }

    pub(super) fn adopt(
        &self,
        fields: &mut Vec<(String, Json)>,
        generation: i64,
        prior_status: &str,
    ) -> Result<i64, DomainError> {
        let generation = generation.checked_add(1).ok_or_else(|| {
            DomainError::new(DomainErrorClass::Internal, "turn generation overflow")
        })?;
        for (key, value) in [
            ("generation", Json::Int(generation.to_string())),
            (
                "provider_turn_key",
                Json::Str(self.provider_turn_key.clone()),
            ),
            ("outstanding_wait_tokens", Json::Array(Vec::new())),
            ("turn_state", Json::Str("open".into())),
            ("disposition", Json::Null),
            ("prior_status", Json::Str(prior_status.into())),
            ("request_ids", Json::Array(Vec::new())),
            ("started_at", Json::Str(turn_timestamp(self.submitted_at))),
        ] {
            put_field(fields, key, value);
        }
        Ok(generation)
    }
}
