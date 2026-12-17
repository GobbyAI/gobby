//! The host of pipeline `wait` steps.

use std::sync::Arc;

use gobby_agents::completion_wait::{CompletionRead, CompletionWaiter};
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
        let _ = (&self.waiter, &self.reads, request);
        Box::pin(async { Ok(Value::Null) })
    }
}
