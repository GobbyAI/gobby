use gobby_core::domain_error::DomainError;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::executor::ActionResult;
use crate::model::CronJob;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemJobAction {
    CodeIndexNightlyRepair,
    CodeIndexPrune,
    MemoryDream,
    AgentWorkspaces,
    FeedbackReview,
}

impl SystemJobAction {
    pub fn for_job(_job: &CronJob) -> Option<Self> {
        // No system worker bindings are enabled before the implementation commit.
        None
    }
}

pub async fn recover_feedback_outcome(
    _db: &Client,
    _run_id: Uuid,
) -> Result<Option<ActionResult>, DomainError> {
    Ok(None)
}
