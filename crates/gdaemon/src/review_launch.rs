//! Native feedback reviewer, kept dormant until spawn admission can bind it.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gobby_agents::completion_wait::{CompletionWaiter, WaitFailure};
use gobby_agents::run_outcome::RunOutcomes;
use gobby_agents::runs::store::HubRuns;
use gobby_agents::runs::{RunRowRead, RunStatus};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_obs::feedback::{
    FeedbackError, FeedbackReviewService, Reviewer, ReviewerError, ReviewerResult,
};
use gobby_templates::{Definition, resolve_definition};
use serde_json::Value;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

const COMPLETION_GRACE: Duration = Duration::from_secs(30);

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

/// Runs an admitted reviewer and reads its separately submitted report.
pub struct NativeFeedbackReviewer<'a> {
    pool: &'a Pool,
    service: &'a FeedbackReviewService,
    completion: Arc<CompletionWaiter>,
    config: ReviewerConfig,
    spawn: &'a dyn ReviewerSpawn,
}

impl<'a> NativeFeedbackReviewer<'a> {
    pub fn new(
        pool: &'a Pool,
        service: &'a FeedbackReviewService,
        completion: Arc<CompletionWaiter>,
        config: ReviewerConfig,
        spawn: &'a dyn ReviewerSpawn,
    ) -> Self {
        Self {
            pool,
            service,
            completion,
            config,
            spawn,
        }
    }

    async fn launch(
        &self,
        prompt: &str,
        duration: Duration,
        assignment: &Assignment<'_>,
    ) -> Result<Uuid, ReviewerError> {
        let name = self
            .config
            .definition
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| {
                launch_error(
                    "configure session_feedback.review.agent with an enabled agent definition",
                )
            })?;
        let project_id = self.config.project_id;
        let definition = self
            .pool
            .read_snapshot(async |tx| {
                Ok::<_, anyhow::Error>(resolve_definition(tx, name, Some(project_id)).await?)
            })
            .await
            .map_err(|error| launch_error(format!("agent resolution failed: {error}")))?;
        let Definition::Found(found) = definition else {
            return Err(launch_error(format!("agent {name:?} not found or invalid")));
        };
        if !found.enabled
            || found
                .body
                .normalized()
                .get("enabled")
                .and_then(Value::as_bool)
                == Some(false)
        {
            return Err(launch_error(format!("agent {name:?} is disabled")));
        }

        let path = self
            .service
            .frozen_report_destination(assignment.review_id)
            .await
            .map_err(launch_error)?;
        let prompt = format!(
            "{prompt}\n\nRead the shared daily report at `{path}` if it exists. Revise its cumulative \
             synthesis with this batch's verified findings, task references, resolutions, and \
             uncertainties. Submit the complete revised narrative as summary_md, without the \
             generated section beginning at <!-- gobby-feedback-outcomes -->. Findings JSON \
             covers only the frozen batch. Use submit_review to publish the shared file."
        );
        assignment
            .capture
            .with_current_binding(self.pool, || ())
            .map_err(launch_error)?;
        self.spawn
            .launch(
                FeedbackLaunch {
                    project_id,
                    definition: name,
                    prompt: &prompt,
                    timeout: duration,
                },
                assignment,
            )
            .await
            .map_err(launch_error)
    }

    async fn read_result(
        &self,
        review_id: Uuid,
        agent_run_id: Uuid,
        wait: Result<Value, WaitFailure>,
    ) -> Result<ReviewerResult, ReviewerError> {
        if let Some(report) = self
            .service
            .submitted_review(review_id, agent_run_id)
            .await
            .map_err(|error| {
                run_error(agent_run_id, format!("invalid review submission: {error}"))
            })?
        {
            return Ok(report);
        }

        let row = self
            .pool
            .read_snapshot(async |tx| HubRuns.run_row(tx, agent_run_id).await)
            .await
            .map_err(|error| run_error(agent_run_id, format!("durable run read failed: {error}")))?
            .ok_or_else(|| run_error(agent_run_id, "has no durable run record"))?;
        if row.status == RunStatus::Timeout
            || (matches!(wait, Err(WaitFailure::TimedOut))
                && matches!(
                    row.status,
                    RunStatus::Queued | RunStatus::Pending | RunStatus::Running
                ))
        {
            return Err(run_error(agent_run_id, "timed out"));
        }
        if row.status != RunStatus::Success {
            if let Some(error) = row.error.as_deref().filter(|_| row.started_at.is_none()) {
                // The reservation already owns this batch. A second launch cannot take it over.
                return Err(ReviewerError::launch_failed(
                    format!("feedback reviewer background launch failed: {error}"),
                    false,
                )
                .for_agent(agent_run_id));
            }
            let detail = row
                .error
                .or(row.result)
                .unwrap_or_else(|| format!("terminal status {}", row.status.as_str()));
            return Err(run_error(agent_run_id, format!("failed: {detail}")));
        }
        Err(run_error(agent_run_id, "did not submit its review report"))
    }
}

impl Reviewer for NativeFeedbackReviewer<'_> {
    fn manages_deadlines(&self) -> bool {
        true
    }

    async fn review(
        &self,
        prompt: &str,
        run_id: Uuid,
        duration: Duration,
    ) -> Result<ReviewerResult, ReviewerError> {
        let capture = match FenceCapture::current_for(self.pool) {
            Some(capture) => capture,
            None if FenceCapture::current().is_some() => {
                return Err(launch_error("reviewer has no lease for this pool"));
            }
            None => self.pool.capture_fence(),
        };
        let deadline = Instant::now() + duration;
        let assignment = Assignment {
            service: self.service,
            capture,
            review_id: run_id,
            project_id: self.config.project_id,
            deadline,
            assigned: OnceLock::new(),
        };
        let launch = assignment
            .capture
            .clone()
            .scope(self.launch(prompt, duration, &assignment));
        let agent_run_id = timeout_at(deadline, launch)
            .await
            .map_err(|_| launch_error("reviewer launch timed out"))??;
        if assignment.assigned.get() != Some(&agent_run_id) {
            return Err(
                launch_error("spawn did not return the assigned reviewer").for_agent(agent_run_id)
            );
        }
        let wait = self
            .completion
            .wait(
                agent_run_id,
                Some(duration.saturating_add(COMPLETION_GRACE)),
                &RunOutcomes(self.pool),
            )
            .await;

        timeout(duration, self.read_result(run_id, agent_run_id, wait))
            .await
            .map_err(|_| run_error(agent_run_id, "timed out reading the review result"))?
    }
}

struct Assignment<'a> {
    service: &'a FeedbackReviewService,
    capture: FenceCapture,
    review_id: Uuid,
    project_id: Uuid,
    deadline: Instant,
    assigned: OnceLock<Uuid>,
}

impl BeforeDispatch for Assignment<'_> {
    fn before_dispatch(
        &self,
        agent_run_id: Uuid,
        child_session_id: Uuid,
    ) -> BoxFut<'_, Result<(), SpawnRefusal>> {
        Box::pin(async move {
            self.service
                .assign_reserved_reviewer(
                    self.review_id,
                    agent_run_id,
                    child_session_id,
                    self.project_id,
                    &self.capture,
                    self.deadline,
                )
                .await
                .map_err(|error| SpawnRefusal::new(error.to_string()))?;
            self.assigned
                .set(agent_run_id)
                .map_err(|_| SpawnRefusal::new("reviewer assignment already recorded"))
        })
    }
}

fn launch_error(error: impl std::fmt::Display) -> ReviewerError {
    ReviewerError::launch_failed(format!("feedback reviewer launch failed: {error}"), false)
}

fn run_error(agent_run_id: Uuid, error: impl std::fmt::Display) -> ReviewerError {
    ReviewerError::failed(format!("feedback reviewer agent {agent_run_id} {error}"))
        .for_agent(agent_run_id)
}

/// Marks reviews interrupted by an earlier daemon's exit.
pub async fn mark_orphans(service: &FeedbackReviewService) -> Result<u64, FeedbackError> {
    service.interrupt_running_reviews().await
}
