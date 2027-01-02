use std::time::Duration;

use gobby_cron::executor::ActionResult;
use gobby_cron::model::{ActionType, CronJob, RunStatus};
use gobby_cron::scheduler::ClaimedRun;
use gobby_cron::system_jobs::SystemJobAction;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError, Request};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::periodic::driver::Backoff;

pub(super) struct DomainActions {
    exchange: watch::Receiver<Option<ExchangeClient>>,
}

impl DomainActions {
    pub(super) fn new(exchange: watch::Receiver<Option<ExchangeClient>>) -> Self {
        Self { exchange }
    }

    pub(super) async fn wait_for_replacement(&self, generation: u64) {
        let mut exchange = self.exchange.clone();
        if exchange
            .wait_for(|worker| {
                worker
                    .as_ref()
                    .is_some_and(|worker| worker.generation() > generation)
            })
            .await
            .is_err()
        {
            // The lease stop signal releases the tracked run if no worker can return.
            std::future::pending::<()>().await;
        }
    }

    pub(super) fn claim(&self, claimed: &ClaimedRun) -> Result<WorkerAction, String> {
        let op = action_op(&claimed.job).ok_or_else(|| {
            let handler = claimed.job.action_config.get("handler");
            match handler.and_then(Value::as_str) {
                Some(name) if !name.is_empty() => format!("No handler registered: '{name}'"),
                _ => "handler action requires 'handler' in action_config".to_owned(),
            }
        })?;
        let exchange = self
            .exchange
            .borrow()
            .clone()
            .ok_or_else(|| "cron action worker is unavailable".to_owned())?;
        Ok(WorkerAction {
            exchange,
            op,
            claim: json!({"claim": {
                "run_id": claimed.run.id,
                "project_id": claimed.job.project_id,
                "machine_id": claimed.run.machine_id,
                "owner_id": claimed.run.scheduler_owner,
            }}),
        })
    }
}

fn action_op(job: &CronJob) -> Option<&'static str> {
    match job.action_type {
        ActionType::AgentSpawn => Some("cron.agent_spawn"),
        ActionType::Pipeline => Some("cron.pipeline_dispatch"),
        ActionType::Shell => None,
        ActionType::Handler => Some(match SystemJobAction::for_job(job)? {
            SystemJobAction::CodeIndexNightlyRepair => "cron.code_index_nightly_repair",
            SystemJobAction::CodeIndexPrune => "cron.code_index_prune",
            SystemJobAction::MemoryDream => "cron.memory_dream",
            SystemJobAction::AgentWorkspaces => "cron.agent_workspaces",
            SystemJobAction::FeedbackReview => "cron.feedback_review",
            SystemJobAction::ProjectPurge => "cron.project_purge",
        }),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkerResult {
    status: WorkerStatus,
    pub(super) error: Option<String>,
    output: Option<String>,
    pub(super) pipeline_execution_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum WorkerStatus {
    Running,
    AwaitingFeedback,
    Completed,
    Skipped,
    Dispatched,
    Failed,
    Finished,
    Timeout,
}

impl WorkerResult {
    pub(super) fn awaiting_feedback(&self) -> bool {
        self.status == WorkerStatus::AwaitingFeedback
    }

    pub(super) fn action(self) -> Result<ActionResult, ExchangeError> {
        let status = match self.status {
            WorkerStatus::Completed => RunStatus::Completed,
            WorkerStatus::Skipped => RunStatus::Skipped,
            WorkerStatus::Dispatched => RunStatus::Dispatched,
            WorkerStatus::Failed => RunStatus::Failed,
            _ => return Err(ExchangeError::Unknown),
        };
        Ok(ActionResult {
            status,
            output: self.output,
            error: self.error,
        })
    }
}

pub(super) struct WorkerAction<C = crate::lifecycle::worker_channel::WorkerLink> {
    exchange: ExchangeClient<C>,
    op: &'static str,
    claim: Value,
}

impl<C: WorkerChannel + Send + 'static> WorkerAction<C> {
    async fn call(
        &self,
        op: &'static str,
        not_after: Option<Instant>,
    ) -> Result<Value, ExchangeError> {
        invoke(&self.exchange, op, self.claim.clone(), not_after).await
    }

    pub(super) fn generation(&self) -> u64 {
        self.exchange.generation()
    }

    pub(super) async fn initial(&self, budget: Duration) -> Result<WorkerResult, ExchangeError> {
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or(ExchangeError::Expired)?;
        self.call(self.op, Some(deadline)).await?;
        self.poll("cron.action_poll").await
    }

    async fn poll(&self, op: &'static str) -> Result<WorkerResult, ExchangeError> {
        let mut backoff = Backoff::new();
        loop {
            let reply = self.call(op, None).await?;
            let result: WorkerResult =
                serde_json::from_value(reply).map_err(|_| ExchangeError::Unknown)?;
            if result.status != WorkerStatus::Running {
                return Ok(result);
            }
            sleep(backoff.next_wait()).await;
        }
    }

    pub(super) async fn follow_pipeline(
        &self,
        project_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<String>, ExchangeError> {
        self.call("cron.pipeline_continue", None).await?;
        let result = self.poll("cron.pipeline_poll").await?;
        match result.status {
            WorkerStatus::Finished => Ok(None),
            WorkerStatus::Timeout => {
                let error = result.error.ok_or(ExchangeError::Unknown)?;
                // The Python owner closes the execution, its active steps and child session.
                if invoke(
                    &self.exchange,
                    "cron.pipeline_failure",
                    json!({"project_id": project_id, "execution_id": execution_id, "error": error}),
                    None,
                )
                .await
                .is_err()
                {
                    tracing::warn!(%execution_id, "cron pipeline timeout cleanup failed");
                }
                Ok(Some(error))
            }
            _ => Err(ExchangeError::Unknown),
        }
    }

    pub(super) async fn release(&self) {
        let _ = self.call("cron.action_release", None).await;
    }
}

async fn invoke<C: WorkerChannel + Send + 'static>(
    exchange: &ExchangeClient<C>,
    op: &'static str,
    params: Value,
    not_after: Option<Instant>,
) -> Result<Value, ExchangeError> {
    let mut backoff = Backoff::new();
    loop {
        if not_after.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(ExchangeError::Expired);
        }
        match exchange.try_request(Request::Invoke {
            op: op.to_owned(),
            params: params.clone(),
            not_after,
        }) {
            Err(ExchangeError::Busy) => sleep(backoff.next_wait()).await,
            Err(error) => return Err(error),
            Ok(reply) => return reply.await.map(|delivered| delivered.reply),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::worker_exchange::ExchangeDriver;
    use crate::lifecycle::worker_handshake::{
        ChannelError, WORKER_PROTOCOL_VERSION, WorkerSession,
    };

    struct PipelineWorker {
        failure: Value,
        delivered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl WorkerChannel for PipelineWorker {
        async fn exchange(&mut self, request: &[u8], _: usize) -> Result<Vec<u8>, ChannelError> {
            let frame: Value = serde_json::from_slice(request).expect("JSON request frame");
            let op = frame["body"]["op"].as_str().expect("operation name");
            let result = match op {
                "cron.pipeline_continue" => Value::Null,
                "cron.pipeline_poll" => {
                    json!({"status": "timeout", "error": self.failure["params"]["error"]})
                }
                _ => {
                    assert_eq!(frame["body"], self.failure);
                    self.delivered
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    Value::Null
                }
            };
            Ok(json!({
                "protocol_version": WORKER_PROTOCOL_VERSION,
                "generation": frame["generation"],
                "operation_id": frame["operation_id"],
                "result": result,
            })
            .to_string()
            .into_bytes())
        }
    }

    #[tokio::test]
    async fn pipeline_timeout_invokes_owner_with_shared_wire_payload() -> anyhow::Result<()> {
        let failure: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/cron_pipeline_failure.json"
        ))?;
        let project_id = serde_json::from_value(failure["params"]["project_id"].clone())?;
        let execution_id = serde_json::from_value(failure["params"]["execution_id"].clone())?;
        let error = failure["params"]["error"]
            .as_str()
            .expect("fixture timeout error")
            .to_owned();
        let (retire, _retires) = tokio::sync::mpsc::unbounded_channel();
        let session = WorkerSession::new(1).expect("generation is nonzero");
        let delivered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (driver, exchange) = ExchangeDriver::spawn(
            PipelineWorker {
                failure,
                delivered: delivered.clone(),
            },
            session,
            retire,
        );
        let action = WorkerAction {
            exchange,
            claim: json!({"claim": {}}),
            op: "cron.pipeline_dispatch",
        };
        let result = action
            .follow_pipeline(project_id, execution_id)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(result, Some(error));
        assert!(delivered.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            driver.drain().await,
            crate::lifecycle::worker_exchange::ExchangeState::Closed
        );
        Ok(())
    }
}
