//! Dormant reviewer interface for the behavior baseline.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::completion_wait::CompletionWaiter;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_obs::feedback::{
    FeedbackError, FeedbackReviewService, Reviewer, ReviewerError, ReviewerResult,
};
use uuid::Uuid;

const BASELINE_REFUSAL: &str = "native feedback reviewer baseline refusal";

/// Selects the installed reviewer definition in its project.
pub struct ReviewerConfig {
    pub project_id: Uuid,
    pub definition: Option<String>,
}

/// Launch input for the reserved reviewer.
pub struct FeedbackLaunch<'a> {
    pub project_id: Uuid,
    pub definition: &'a str,
    pub prompt: &'a str,
    pub timeout: Duration,
}

/// A launch or assignment refusal before the reviewer starts.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SpawnRefusal(String);

impl SpawnRefusal {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Persists the reviewer assignment after reservation and before dispatch.
pub trait BeforeDispatch: Sync {
    fn before_dispatch(
        &self,
        agent_run_id: Uuid,
        child_session_id: Uuid,
    ) -> BoxFut<'_, Result<(), SpawnRefusal>>;
}

/// Reserves and launches a child only after the assignment succeeds.
pub trait ReviewerSpawn: Sync {
    fn launch<'a>(
        &'a self,
        request: FeedbackLaunch<'a>,
        assign: &'a dyn BeforeDispatch,
    ) -> BoxFut<'a, Result<Uuid, SpawnRefusal>>;
}

/// Native review entry point used by the isolated tests.
pub struct NativeFeedbackReviewer<'a> {
    _spawn: &'a dyn ReviewerSpawn,
}

impl<'a> NativeFeedbackReviewer<'a> {
    pub fn new(
        _pool: &'a Pool,
        _service: &'a FeedbackReviewService,
        _completion: Arc<CompletionWaiter>,
        _config: ReviewerConfig,
        spawn: &'a dyn ReviewerSpawn,
    ) -> Self {
        Self { _spawn: spawn }
    }
}

impl Reviewer for NativeFeedbackReviewer<'_> {
    async fn review(
        &self,
        _prompt: &str,
        _run_id: Uuid,
        _timeout: Duration,
    ) -> Result<ReviewerResult, ReviewerError> {
        Err(ReviewerError::launch_failed(BASELINE_REFUSAL, false))
    }
}

/// Marks reviews interrupted by an earlier daemon's exit.
pub async fn mark_orphans(_service: &FeedbackReviewService) -> Result<u64, FeedbackError> {
    Err(FeedbackError::Invalid(BASELINE_REFUSAL.to_owned()))
}
