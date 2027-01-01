use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::executor::ActionResult;
use crate::jobs::storage_error;
use crate::model::{ActionType, CronJob, RunStatus};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemJobAction {
    CodeIndexNightlyRepair,
    CodeIndexPrune,
    MemoryDream,
    AgentWorkspaces,
    FeedbackReview,
    ProjectPurge,
}

impl SystemJobAction {
    pub fn for_job(job: &CronJob) -> Option<Self> {
        if job.action_type != ActionType::Handler {
            return None;
        }
        match job.action_config.get("handler")?.as_str()? {
            "code-index:nightly-repair" => Some(Self::CodeIndexNightlyRepair),
            "code-index:prune" => Some(Self::CodeIndexPrune),
            "memory.dream" => Some(Self::MemoryDream),
            "agent.workspaces" => Some(Self::AgentWorkspaces),
            "feedback.review" => Some(Self::FeedbackReview),
            "projects:purge-expired" => Some(Self::ProjectPurge),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum FeedbackOutcome {
    Missing,
    Running,
    Finished(ActionResult),
}

pub async fn recover_feedback_outcome(
    db: &Client,
    run_id: Uuid,
) -> Result<FeedbackOutcome, DomainError> {
    let Some(row) = db
        .query_opt(
            "SELECT status, error, rows_considered, actions FROM feedback_review_runs WHERE id = $1",
            &[&run_id],
        )
        .await
        .map_err(storage_error)?
    else {
        return Ok(FeedbackOutcome::Missing);
    };
    let status: String = row.try_get("status").map_err(storage_error)?;
    let result = match status.as_str() {
        "completed" | "partial" => {
            let rows: i32 = row.try_get("rows_considered").map_err(storage_error)?;
            let actions: Option<Value> = row.try_get("actions").map_err(storage_error)?;
            let actions = actions.unwrap_or(Value::Null);
            let reviewer = actions["reviewer_agent_run_id"].as_str().unwrap_or("None");
            let tasks = actions["filed"].as_array().map_or(0, Vec::len);
            let deduplicated = actions["deduplicated"].as_i64().unwrap_or_default();
            ActionResult {
                status: RunStatus::Completed,
                output: Some(format!(
                    "feedback review: run {run_id}, reviewer {reviewer}, {rows} row(s), \
                     {tasks} task(s) filed, {deduplicated} deduplicated"
                )),
                error: None,
            }
        }
        "failed" | "interrupted" => {
            let error: Option<String> = row.try_get("error").map_err(storage_error)?;
            ActionResult {
                status: RunStatus::Failed,
                output: None,
                error: Some(error.unwrap_or_else(|| format!("Feedback review {status}"))),
            }
        }
        "running" => return Ok(FeedbackOutcome::Running),
        _ => {
            return Err(DomainError::new(
                DomainErrorClass::Internal,
                "invalid stored feedback review status",
            ));
        }
    };
    Ok(FeedbackOutcome::Finished(result))
}
