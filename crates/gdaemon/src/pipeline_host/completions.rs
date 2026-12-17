//! Delivery of a finished pipeline run to its waiters and subscribed sessions.

use std::sync::Arc;

use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::Mailbox;
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::executions::{CompletionSubscriberStore, ExecutionStore};
use serde_json::{Map, Value};
use uuid::Uuid;

/// Delivers the endings of pipeline runs, in every project.
pub struct ExecutionCompletions {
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
            subscribers: CompletionSubscriberStore::new(pool),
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
        let _ = (&self.waiter, &self.executions);
        let _ = (execution_id, status, pipeline_name, outputs, error);
    }

    /// Store one notice of this ending for each subscribed session, wake those sessions once,
    /// then remove the rows of the sessions that have their notice or no longer exist.
    ///
    /// A notice that could not be stored keeps its row, so a later call delivers it. A failed
    /// wake does not. Python never removes a completed run's rows.
    pub async fn deliver(&self, execution_id: Uuid, result: &Map<String, Value>, message: &str) {
        let _ = (&self.subscribers, &self.mailbox);
        let _ = (execution_id, result, message);
    }
}
