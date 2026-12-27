//! Dormant feedback review service. Its caller supplies an admitted clock and reviewer.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolError, TransactionError};
use gobby_templates::prompt_loader::load_prompt;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use self::findings::Findings;
use self::store::{Batch, Run};
pub use reads::FeedbackFilter;

mod actions;
mod digest;
mod findings;
mod reads;
mod report;
mod store;

/// Trusted deployment configuration for one feedback service.
pub struct FeedbackConfig {
    pub project_root: PathBuf,
    pub prompt_name: String,
    pub max_rows_per_run: i64,
    pub max_tasks_per_run: usize,
    pub reviewer_timeout: Duration,
}

/// A reviewer supplies findings and synthesis. The daemon chooses the report destination.
#[derive(Clone)]
pub struct ReviewerResult {
    pub agent_run_id: Option<Uuid>,
    pub findings: Value,
    pub summary_md: Option<String>,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ReviewerError {
    message: String,
    agent_run_id: Option<Uuid>,
    launch: bool,
    transient: bool,
}

impl ReviewerError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            agent_run_id: None,
            launch: false,
            transient: false,
        }
    }

    pub fn for_agent(mut self, agent_run_id: Uuid) -> Self {
        self.agent_run_id = Some(agent_run_id);
        self
    }

    pub fn launch_failed(message: impl Into<String>, transient: bool) -> Self {
        Self {
            message: message.into(),
            agent_run_id: None,
            launch: true,
            transient,
        }
    }
}

/// Port used by the dormant service. Launch and transport belong to the caller.
pub trait Reviewer {
    fn review(
        &self,
        prompt: &str,
        run_id: Uuid,
        timeout: Duration,
    ) -> impl Future<Output = Result<ReviewerResult, ReviewerError>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum FeedbackError {
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error("invalid feedback review data: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Id(#[from] uuid::Error),
    #[error(transparent)]
    Task(#[from] gobby_tasks::write::WriteError),
    #[error(transparent)]
    Reviewer(#[from] ReviewerError),
    #[error("feedback reviewer timed out")]
    Timeout,
    #[error("feedback filesystem operation failed: {0}")]
    Filesystem(#[from] std::io::Error),
    #[error("feedback publication did not finish: {0}")]
    Publication(#[from] tokio::task::JoinError),
    #[error("{0}")]
    Invalid(String),
}

/// Mirrors Python's feedback tables and reports, with one captured lease per invocation.
pub struct FeedbackReviewService {
    pool: Arc<Pool>,
    config: FeedbackConfig,
}

impl FeedbackReviewService {
    pub fn new(pool: Arc<Pool>, config: FeedbackConfig) -> Self {
        Self { pool, config }
    }

    /// Admit and freeze a run on the current lease, or replay its exact prior outcome.
    pub async fn run_review(
        &self,
        reviewer: &impl Reviewer,
        id: Uuid,
        dry_run: bool,
        started_at: DateTime<Utc>,
    ) -> Result<Value, FeedbackError> {
        let capture = crate::authority::admit(&self.pool)?;
        capture
            .clone()
            .scope(async {
                match self.freeze(id, dry_run, started_at).await? {
                    Batch::Empty => {
                        Ok(json!({"status":"no_rows", "run_id":null, "rows_considered":0}))
                    }
                    Batch::Existing(outcome) => Ok(outcome),
                    Batch::Frozen(run) => {
                        let mut cancellation =
                            CancelledRun(Some((self.pool.clone(), capture.clone(), id)));
                        let result = self.review_frozen(reviewer, run, capture).await;
                        if let Err(error) = &result {
                            let failed = store::fail_run(&self.pool, id, &error.to_string()).await;
                            cancellation.0 = None;
                            failed?;
                        }
                        cancellation.0 = None;
                        result
                    }
                }
            })
            .await
    }

    /// Reserve the immutable inputs for a reviewer whose lifecycle is managed separately.
    pub async fn freeze_batch(
        &self,
        id: Uuid,
        dry_run: bool,
        started_at: DateTime<Utc>,
    ) -> Result<(), FeedbackError> {
        let capture = crate::authority::admit(&self.pool)?;
        capture
            .scope(async {
                match self.freeze(id, dry_run, started_at).await? {
                    Batch::Empty => Err(FeedbackError::Invalid(
                        "No feedback batch was available".into(),
                    )),
                    Batch::Existing(_) | Batch::Frozen(_) => Ok(()),
                }
            })
            .await
    }

    /// Bind the reviewer run to a frozen batch with a daemon-derived report destination.
    pub async fn assign_reviewer(&self, id: Uuid, agent_run_id: Uuid) -> Result<(), FeedbackError> {
        let capture = crate::authority::admit(&self.pool)?;
        capture.scope(self.pool.fenced_transaction(None, async |tx| {
            let run = store::locked_run(tx, id).await?;
            run.require_running()?;
            let path = report::destination(&self.config.project_root, &run);
            let assignment = json!({"reviewer_agent_run_id": agent_run_id, "report_path": report_path(&path)?});
            tx.execute(
                "UPDATE feedback_review_runs SET actions = COALESCE(actions, '{}'::jsonb) || $2 WHERE id = $1",
                &[&id, &assignment],
            ).await?;
            Ok(())
        })).await
    }

    /// The caller identity is supplied by request admission. It is absent from reviewer data.
    pub async fn submit_review(
        &self,
        id: Uuid,
        admitted_session: Uuid,
        findings: Value,
        summary: &str,
    ) -> Result<Value, FeedbackError> {
        if summary.trim().is_empty() {
            return Err(FeedbackError::Invalid(
                "A nonblank Markdown summary is required".into(),
            ));
        }
        let capture = crate::authority::admit(&self.pool)?;
        let pool = self.pool.clone();
        let root = self.config.project_root.clone();
        let summary = summary.to_owned();
        // Once started, keep the transaction alive through its publication and commit,
        // even if the request future awaiting the result is cancelled.
        tokio::spawn(capture.clone().scope(async move {
            pool.fenced_transaction(None, async |tx| {
                let run = store::locked_run(tx, id).await?;
                run.require_running()?;
                let owner: Option<Uuid> = assigned_reviewer(&run)?;
                let caller = tx
                    .query_opt(
                        "SELECT child_session_id FROM agent_runs WHERE id = $1",
                        &[&owner],
                    )
                    .await?
                    .map(|row| row.try_get::<_, Option<Uuid>>(0))
                    .transpose()?
                    .flatten();
                if caller != Some(admitted_session) {
                    return Err(FeedbackError::Invalid(
                        "Only the assigned reviewer may submit this review".into(),
                    ));
                }
                Findings::validate(&findings, &run.observations)?;
                let path = report::destination(&root, &run);
                let destination = report_path(&path)?;
                if run.actions["report_path"].as_str() != Some(destination) {
                    return Err(FeedbackError::Invalid(
                        "Feedback review has no valid Markdown destination".into(),
                    ));
                }
                let previous = store::report_history(tx, &run, destination).await?;
                let digest =
                    digest::render(tx, previous, &run, &findings, &run.actions, false).await?;
                let manuscript = report::combine(&summary, &digest);
                tx.execute(
                    "UPDATE feedback_review_runs SET findings = $2, digest_md = $3 WHERE id = $1",
                    &[&id, &findings, &summary],
                )
                .await?;
                report::publish(pool.clone(), capture, root, &path, run.dry_run, &manuscript)
                    .await?;
                Ok(json!({"success": true, "run_id": id, "report_path": destination}))
            })
            .await
        }))
        .await?
    }

    /// Startup reconciliation for a successor, before it opens feedback admission.
    pub async fn interrupt_running_reviews(&self) -> Result<u64, FeedbackError> {
        let capture = crate::authority::admit(&self.pool)?;
        capture.scope(self.pool.fenced_transaction(None, async |tx| {
            store::admission_lock(tx).await?;
            Ok(tx.execute(
                "UPDATE feedback_review_runs SET status = 'interrupted', completed_at = now() WHERE status = 'running'", &[],
            ).await?)
        })).await
    }

    async fn freeze(
        &self,
        id: Uuid,
        dry_run: bool,
        started_at: DateTime<Utc>,
    ) -> Result<Batch, FeedbackError> {
        store::freeze(
            &self.pool,
            id,
            dry_run,
            started_at,
            self.config.max_rows_per_run,
        )
        .await
    }

    async fn review_frozen(
        &self,
        reviewer: &impl Reviewer,
        run: Run,
        capture: FenceCapture,
    ) -> Result<Value, FeedbackError> {
        let mut attempts = Vec::new();
        let (answer, validated) = self.distill(reviewer, &run, &mut attempts).await?;
        let mut actions = actions::initial_outcomes(&validated);
        let path = report::destination(&self.config.project_root, &run);
        let destination = report_path(&path)?;
        actions["review_attempts"] = json!(attempts);
        actions["reviewer_agent_run_id"] = json!(answer.agent_run_id);
        actions["report_path"] = json!(destination);
        store::checkpoint(&self.pool, run.id, &answer.findings, &actions).await?;
        actions::apply(
            &mut actions::Filing {
                pool: &self.pool,
                config: &self.config,
                run: &run,
                findings: &answer.findings,
                actions: &mut actions,
            },
            &validated,
        )
        .await?;
        let observations = i32::try_from(run.observations.len())
            .map_err(|_| FeedbackError::Invalid("feedback batch exceeds storage limit".into()))?;
        let pool = self.pool.clone();
        let root = self.config.project_root.clone();
        tokio::spawn(capture.clone().scope(async move {
            let destination = report_path(&path)?;
            pool.fenced_transaction(None, async |tx| {
                store::locked_run(tx, run.id).await?.require_running()?;
                let previous = store::report_history(tx, &run, destination).await?;
                let digest =
                    digest::render(tx, previous, &run, &answer.findings, &actions, true).await?;
                let digest = match answer.summary_md {
                    Some(summary) => report::combine(&summary, &digest),
                    None => digest,
                };
                let status =
                    store::complete(tx, &run, &answer.findings, &mut actions, &digest).await?;
                report::publish(pool.clone(), capture, root, &path, run.dry_run, &digest).await?;
                Ok(store::outcome(
                    run.id,
                    status,
                    run.dry_run,
                    observations,
                    &actions,
                ))
            })
            .await
        }))
        .await?
    }

    async fn distill(
        &self,
        reviewer: &impl Reviewer,
        run: &Run,
        attempts: &mut Vec<Value>,
    ) -> Result<(ReviewerResult, Findings), FeedbackError> {
        let prompt = load_prompt(&self.pool, &self.config.prompt_name, None)
            .await
            .map_err(|error| FeedbackError::Invalid(error.to_string()))?;
        let context = Map::from_iter([
            ("run_id".into(), json!(run.id)),
            ("max_tasks".into(), json!(self.config.max_tasks_per_run)),
        ]);
        let renderer = Templates::new();
        let prompt = prompt
            .render(
                &context,
                true,
                Some(&|content, context| {
                    renderer
                        .render(TemplateMode::Prompt, content, context)
                        .map_err(|error| error.to_string())
                }),
            )
            .map_err(|error| FeedbackError::Invalid(error.to_string()))?;
        for index in 0..2 {
            let started = Utc::now();
            attempts.push(
                json!({"phase": "review", "status": "running", "started_at": started.to_rfc3339()}),
            );
            store::attempts(&self.pool, run.id, attempts).await?;
            let timeout = self.config.reviewer_timeout;
            let result =
                tokio::time::timeout(timeout, reviewer.review(&prompt, run.id, timeout)).await;
            let result = match result {
                Ok(result) => result.map_err(FeedbackError::from),
                Err(_) => Err(FeedbackError::Timeout),
            };
            let current = store::current_run(&self.pool, run.id).await?;
            let outcome =
                if let (Some(findings), Some(summary)) = (&current.findings, &current.digest) {
                    Ok(ReviewerResult {
                        agent_run_id: assigned_reviewer(&current)?,
                        findings: findings.clone(),
                        summary_md: Some(summary.clone()),
                    })
                } else {
                    result
                };
            let attempt = &mut attempts[index];
            attempt["completed_at"] = json!(Utc::now().to_rfc3339());
            if let Ok(answer) = &outcome {
                attempt["phase"] = json!("validation");
                attempt["agent_run_id"] = json!(answer.agent_run_id);
            }
            let outcome = outcome.and_then(|answer| {
                let validated = Findings::validate(&answer.findings, &run.observations)?;
                Ok((answer, validated))
            });
            let mut retry = false;
            match &outcome {
                Ok(_) => attempt["status"] = json!("completed"),
                Err(error) => {
                    attempt["status"] = json!("failed");
                    attempt["error"] = json!(error.to_string());
                    if let FeedbackError::Reviewer(error) = error {
                        attempt["agent_run_id"] = json!(error.agent_run_id);
                        if error.launch {
                            attempt["phase"] = json!("launch");
                            retry = index == 0 && error.transient;
                        }
                    }
                }
            }
            store::attempts(&self.pool, run.id, attempts).await?;
            if !retry {
                return outcome;
            }
        }
        Err(FeedbackError::Invalid(
            "feedback review retry exhausted".into(),
        ))
    }
}

struct CancelledRun(Option<(Arc<Pool>, FenceCapture, Uuid)>);

impl Drop for CancelledRun {
    fn drop(&mut self) {
        if let (Some((pool, capture, id)), Ok(runtime)) =
            (self.0.take(), tokio::runtime::Handle::try_current())
        {
            runtime.spawn(capture.scope(async move {
                let _ = store::interrupt_cancelled_run(&pool, id).await;
            }));
        }
    }
}

fn assigned_reviewer(run: &Run) -> Result<Option<Uuid>, FeedbackError> {
    run.actions["reviewer_agent_run_id"]
        .as_str()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(FeedbackError::from)
}

fn report_path(path: &std::path::Path) -> Result<&str, FeedbackError> {
    path.to_str()
        .ok_or_else(|| FeedbackError::Invalid("Feedback report path is not UTF-8".into()))
}
