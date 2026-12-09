use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StatusTransition {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub status: String,
    pub transitioned_at: DateTime<Utc>,
    pub seq_num: Option<i32>,
    pub source: String,
    pub session_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEffects {
    pub session_id: Uuid,
    pub project_id: Uuid,
    /// Empty for a transition without a second session event.
    pub event: &'static str,
    pub transition: Option<StatusTransition>,
}
