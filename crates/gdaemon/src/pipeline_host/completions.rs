//! Delivery of a finished pipeline run to its waiters and subscribed sessions.

use std::sync::Arc;

use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::Mailbox;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_pipelines::executions::{CompletionSubscriberStore, ExecutionStore};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::reads::execution_result;

/// Delivers the endings of pipeline runs, in every project.
pub struct ExecutionCompletions {
    pool: Arc<Pool>,
    waiter: Arc<CompletionWaiter>,
    executions: ExecutionStore,
    subscribers: CompletionSubscriberStore,
    mailbox: Arc<Mailbox>,
}

impl ExecutionCompletions {
    /// `waiter` is the one that [`super::PipelineWaitHost`] waits on.
    pub fn new(pool: Arc<Pool>, waiter: Arc<CompletionWaiter>, mailbox: Arc<Mailbox>) -> Self {
        Self {
            waiter,
            executions: ExecutionStore::new(Arc::clone(&pool), None),
            subscribers: CompletionSubscriberStore::new(Arc::clone(&pool)),
            pool,
            mailbox,
        }
    }

    /// The executor's `notify_completion`: release the waiters, then [`Self::deliver`]. The
    /// run's continuation prompt joins the result, as Python's registry adds it.
    ///
    /// Python's message keyed on certain output names is not reproduced.
    pub async fn notify_completion(
        &self,
        execution_id: Uuid,
        status: &str,
        pipeline_name: &str,
        outputs: Option<&Map<String, Value>>,
        error: Option<&str>,
    ) {
        let lease = self.pool.effective_capture();
        if status == "interrupted" {
            let result = Map::from_iter([
                ("status".to_owned(), Value::from(status)),
                ("pipeline_name".to_owned(), Value::from(pipeline_name)),
                ("error".to_owned(), Value::from(super::reads::INTERRUPTED)),
            ]);
            let message = format!(
                "[Completion Notification] Pipeline \"{pipeline_name}\" ({execution_id}) was interrupted.\n\
                 Status: interrupted (daemon restarted)\nYou may retry with run_pipeline."
            );
            self.notify_and_deliver(&lease, execution_id, result, &message)
                .await;
            return;
        }
        // Without the row the result goes out without its prompt; the row still has it.
        let prompt = match self.executions.get_execution(execution_id).await {
            Ok(run) => run.and_then(|run| run.continuation_prompt),
            Err(failure) => {
                tracing::warn!(
                    target: "gobby",
                    %execution_id,
                    error_class = failure.class().as_str(),
                    "The continuation prompt of an ended run could not be read"
                );
                None
            }
        };
        let result = execution_result(
            status,
            pipeline_name,
            outputs.map(|outputs| Value::Object(outputs.clone())),
            error,
            prompt.as_deref(),
        );
        self.notify_and_deliver(&lease, execution_id, result, "")
            .await;
    }

    async fn notify_and_deliver(
        &self,
        lease: &FenceCapture,
        execution_id: Uuid,
        result: Map<String, Value>,
        message: &str,
    ) {
        // Waiters first, so that no mailbox fault or lock holds them.
        if !can_deliver(lease) {
            return;
        }
        self.waiter
            .notify(execution_id, &Value::Object(result.clone()));
        lease
            .clone()
            .scope(self.deliver_bound(lease, execution_id, &result, message))
            .await;
    }

    /// Store one notice of this ending for each subscribed session, wake those sessions once,
    /// then remove the rows of the sessions that have their notice or no longer exist.
    ///
    /// A notice that could not be stored keeps its row, so a later call delivers it. A failed
    /// wake does not. Python never removes a completed run's rows.
    pub async fn deliver(&self, execution_id: Uuid, result: &Map<String, Value>, message: &str) {
        let lease = self.pool.effective_capture();
        lease
            .clone()
            .scope(self.deliver_bound(&lease, execution_id, result, message))
            .await;
    }

    async fn deliver_bound(
        &self,
        lease: &FenceCapture,
        execution_id: Uuid,
        result: &Map<String, Value>,
        message: &str,
    ) {
        let mut sessions = match self
            .subscribers
            .get_completion_subscribers(execution_id)
            .await
        {
            Ok(sessions) => sessions,
            Err(failure) => {
                tracing::warn!(
                    target: "gobby",
                    %execution_id,
                    error_class = failure.class().as_str(),
                    "The subscribers of an ended run could not be read"
                );
                return;
            }
        };
        if sessions.is_empty() {
            return;
        }
        sessions.sort_unstable();

        let mut served = Vec::with_capacity(sessions.len());
        let mut notices = Vec::with_capacity(sessions.len());
        for session_id in sessions {
            if !can_deliver(lease) {
                return;
            }
            match self
                .mailbox
                .write_completion_notice(session_id, execution_id, result, message)
                .await
            {
                Ok(Some(notice)) => {
                    served.push(session_id);
                    notices.push(notice);
                }
                // The session no longer exists, so nobody is left to notify.
                Ok(None) => served.push(session_id),
                Err(failure) => tracing::warn!(
                    target: "gobby",
                    %execution_id,
                    %session_id,
                    error_class = failure.class().as_str(),
                    "The completion notice of a subscribed session could not be stored"
                ),
            }
        }

        // A notice that is already read is skipped by the wake.
        if !can_deliver(lease) {
            return;
        }
        self.mailbox.wake_completion_notices(&notices).await;

        if !can_deliver(lease) {
            return;
        }
        if let Err(failure) = self
            .subscribers
            .remove_completion_subscribers(execution_id, Some(&served))
            .await
        {
            tracing::warn!(
                target: "gobby",
                %execution_id,
                sessions = served.len(),
                error_class = failure.class().as_str(),
                "The served subscribers of an ended run could not be removed"
            );
        }
    }
}

fn can_deliver(lease: &FenceCapture) -> bool {
    if lease.is_current() && !lease.refused() {
        return true;
    }
    lease.note_refused();
    false
}
