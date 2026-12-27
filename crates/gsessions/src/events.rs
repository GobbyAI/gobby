use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StatusTransition {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub status: String,
    pub transitioned_at: DateTime<Utc>,
    pub seq_num: Option<i32>,
    pub source: String,
    pub session_ref: Option<String>,
    /// Local pulse order captured while the terminal mutation still holds its row lock.
    #[serde(skip)]
    pub pulse_fence: Option<u64>,
}

impl PartialEq for StatusTransition {
    fn eq(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.project_id == other.project_id
            && self.agent_run_id == other.agent_run_id
            && self.status == other.status
            && self.transitioned_at == other.transitioned_at
            && self.seq_num == other.seq_num
            && self.source == other.source
            && self.session_ref == other.session_ref
    }
}

impl Eq for StatusTransition {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEffects {
    pub session_id: Uuid,
    pub project_id: Uuid,
    /// Empty for a transition without a second session event.
    pub event: &'static str,
    pub transition: Option<StatusTransition>,
}
