//! The host of pipeline `wait` steps.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::completion_wait::{self, CompletionRead, CompletionWaiter, DurableCompletion};
use gobby_pipelines::executor::{BoxFuture, WaitFailure, WaitHost, WaitRequest};
use serde_json::Value;

/// Waits on any completion this process delivers or a durable row settles.
///
/// The request's project, execution and session never restrict the answer. Dropping the wait
/// ends it, and a limit past what the clock holds is capped by the waiter.
pub struct PipelineWaitHost {
    waiter: Arc<CompletionWaiter>,
    reads: Arc<dyn CompletionRead>,
}

impl PipelineWaitHost {
    /// `waiter` is the one that [`super::ExecutionCompletions`] notifies.
    pub fn new(waiter: Arc<CompletionWaiter>, reads: Arc<dyn CompletionRead>) -> Self {
        Self { waiter, reads }
    }
}

impl WaitHost for PipelineWaitHost {
    fn wait(&self, request: WaitRequest) -> BoxFuture<'_, Result<Value, WaitFailure>> {
        let completion_id = request.completion_id;
        let limit = request.timeout;
        Box::pin(async move {
            // A spent limit never waits: like Python's `wait_for`, it refuses a settled row
            // too. Only a row that is known to be absent reads as unknown.
            if limit == Some(Duration::ZERO) {
                return match self.reads.read(completion_id).await {
                    Ok(DurableCompletion::Missing) => Err(WaitFailure::NotRegistered),
                    _ => Err(WaitFailure::TimedOut),
                };
            }
            self.waiter
                .wait(completion_id, limit, &*self.reads)
                .await
                .map_err(|failure| match failure {
                    completion_wait::WaitFailure::Missing => WaitFailure::NotRegistered,
                    completion_wait::WaitFailure::TimedOut => WaitFailure::TimedOut,
                })
        })
    }
}
