use chrono::{DateTime, Utc};

/// The latest queued prompt observed by the provider's transcript reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptObservation {
    pub provider_turn_key: String,
    pub submitted_at: DateTime<Utc>,
}
